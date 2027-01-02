//! Private bounded texture upload and a single alpha-blended quad batch.
use crate::SurfaceTarget;
use crate::atlas::{Allocator, MAX_SIDE, Slot};
use crate::device::{self, ErrorScopes};
use crate::gpu_timing::{GpuTiming, Pass};
use crate::image_upload::{Uploads, has_mips};
use crate::images::{Texels, widen};
use crate::label::Overlay;
use crate::renderer::{FrameTelemetry, PresentPolicy, RenderError, telemetry::elapsed_ns};
use crate::shaders::{LayerRun, ShaderScene, Shaders, touched};
use crate::surface_setup::{self, Refused};
use bmux_frontend_runtime::geometry::PhysicalSize;
use bmux_gpu::{GpuContext, PipelineCacheFile};
use bmux_render_policy::AdapterRequest;
use bmux_render_shaders::Layer;
use bmux_shader_graph::{Graph, Rect};
use bmux_tui::image::ImagePayload;
use std::path::Path;

/// Backgrounds, letters and lines of a window of the smallest text. Buffers follow what frames
/// need, so only such a window pays for them.
const MAX_INSTANCES: usize = 3_000_000;
const MAX_RETAINED_BYTES: u64 = 256 * 1024 * 1024;

fn retained_size_allowed(size: PhysicalSize) -> bool {
    u64::from(size.width) * u64::from(size.height) * 4 <= MAX_RETAINED_BYTES
}

/// The kinds of bitmap an atlas holds, each in textures of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bitmap {
    /// One coverage byte per texel, tinted by the quad's colour.
    Mask,
    /// Four sRGB RGBA bytes per texel: colour glyphs and small images.
    Rgba,
}

impl Bitmap {
    const fn format(self) -> wgpu::TextureFormat {
        match self {
            Self::Mask => wgpu::TextureFormat::R8Unorm,
            Self::Rgba => wgpu::TextureFormat::Rgba8UnormSrgb,
        }
    }
    const fn texel_bytes(self) -> u32 {
        match self {
            Self::Mask => 1,
            Self::Rgba => 4,
        }
    }
    /// The most layers of [`MAX_SIDE`] texels: 64 MiB of either kind.
    const fn max_layers(self) -> u32 {
        match self {
            Self::Mask => 4,
            Self::Rgba => 1,
        }
    }
}

/// One atlas: which texels are whose, and the texture holding them (one texel until the first
/// bitmap). No copy of the texels is kept: what an emptied atlas held is uploaded again from
/// the caches the slots are kept in.
struct Atlas {
    kind: Bitmap,
    allocator: Allocator,
    texture: wgpu::Texture,
    size: (u32, u32),
}

fn atlas_texture(device: &wgpu::Device, kind: Bitmap, (side, layers): (u32, u32)) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(match kind {
            Bitmap::Mask => "glyph coverage atlas",
            Bitmap::Rgba => "colour atlas",
        }),
        size: wgpu::Extent3d {
            width: side.max(1),
            height: side.max(1),
            depth_or_array_layers: layers,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: kind.format(),
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

impl Atlas {
    fn new(device: &wgpu::Device, kind: Bitmap) -> Self {
        let limits = device.limits();
        let allocator = Allocator::new(
            MAX_SIDE.min(limits.max_texture_dimension_2d),
            kind.max_layers().min(limits.max_texture_array_layers),
        );
        let size = allocator.size();
        Self {
            kind,
            allocator,
            texture: atlas_texture(device, kind, size),
            size,
        }
    }

    /// Give the texture the allocator's size, keeping the texels where they are when `keep`.
    /// Returns whether the texture changed (its bind group must follow).
    fn resize(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, keep: bool) -> bool {
        let size = self.allocator.size();
        if size == self.size {
            return false;
        }
        let texture = atlas_texture(device, self.kind, size);
        let (side, layers) = self.size;
        if keep && side > 0 {
            let mut encoder = device.create_command_encoder(&Default::default());
            encoder.copy_texture_to_texture(
                self.texture.as_image_copy(),
                texture.as_image_copy(),
                wgpu::Extent3d {
                    width: side,
                    height: side,
                    depth_or_array_layers: layers,
                },
            );
            // Submitted now, after the uploads already queued and before those to come.
            queue.submit([encoder.finish()]);
        }
        self.texture = texture;
        self.size = size;
        true
    }
}

/// How many quads a buffer should hold for `required`, given it holds `current` and frames
/// have lately needed at most `recent`: grown to a power of two, and shrunk once it is more
/// than four times what they needed.
fn instance_capacity(required: usize, current: usize, recent: usize) -> Result<usize, RenderError> {
    /// Never worth shrinking below.
    const SMALL: usize = 4096;
    if required > MAX_INSTANCES {
        return Err(RenderError::Capacity("quad batch exceeds instance limit"));
    }
    let wanted = recent.max(required).max(1);
    if (1..=current).contains(&required.max(1)) && current <= wanted.max(SMALL).saturating_mul(4) {
        return Ok(current);
    }
    let base = if required > current { required } else { wanted };
    Ok(base.max(64).next_power_of_two().min(MAX_INSTANCES))
}

/// The most quads recent frames drew: over the last full window of frames and the one going on.
#[derive(Default)]
struct RecentPeak {
    last: usize,
    now: usize,
    frames: u32,
}

impl RecentPeak {
    const WINDOW: u32 = 120;

    fn note(&mut self, used: usize) -> usize {
        self.now = self.now.max(used);
        let peak = self.now.max(self.last);
        self.frames += 1;
        if self.frames == Self::WINDOW {
            *self = Self {
                last: self.now,
                now: 0,
                frames: 0,
            };
        }
        peak
    }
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
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct Instance {
    /// Left, top, right and bottom edges in clip space.
    rect: [f32; 4],
    /// The atlas texels at those edges.
    texels: [f32; 4],
    /// Linear RGBA, normalized.
    color: [u16; 4],
    /// What the quad is filled with ([`SOLID`], [`MASK`], [`RGBA`]) in the low byte, and the
    /// atlas layer above it.
    paint: u32,
}

const SOLID: u32 = 0;
const MASK: u32 = 1;
const RGBA: u32 = 2;

impl Instance {
    const ATTRIBUTES: [wgpu::VertexAttribute; 4] =
        wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Unorm16x4, 3 => Uint32];
    const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &Self::ATTRIBUTES,
    };
}

fn unorm16(value: f32) -> u16 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within 0..=65535.
    let value = (value.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
    value
}

/// Part of the retained composition moved this frame, in whole pixels: its rows
/// `from..from + height` shown at `to` instead, over columns `x..x + width`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shift {
    pub x: u32,
    pub width: u32,
    pub from: u32,
    pub to: u32,
    pub height: u32,
}

/// See [`Gpu::scratch`].
struct Scratch {
    texture: wgpu::Texture,
    /// What shows it if it becomes the retained composition.
    bind: wgpu::BindGroup,
    used: std::time::Instant,
}

/// The parts of a `width` x `height` image that `shifts` leave alone: with where they move to,
/// they cover it exactly once.
fn still_areas(shifts: &[Shift], width: u32, height: u32) -> Vec<Shift> {
    let mut rows = vec![0, height];
    rows.extend(
        shifts
            .iter()
            .flat_map(|shift| [shift.to, shift.to + shift.height]),
    );
    rows.sort_unstable();
    rows.dedup();
    let mut areas: Vec<Shift> = Vec::new();
    for edges in rows.windows(2) {
        let (top, rows) = (edges[0], edges[1] - edges[0]);
        let mut moved: Vec<(u32, u32)> = shifts
            .iter()
            .filter(|shift| shift.to <= top && top < shift.to + shift.height)
            .map(|shift| (shift.x, shift.x + shift.width))
            .collect();
        moved.sort_unstable();
        moved.push((width, width));
        let mut left = 0;
        for (from, to) in moved {
            if from > left {
                areas.push(Shift {
                    x: left,
                    width: from - left,
                    from: top,
                    to: top,
                    height: rows,
                });
            }
            left = left.max(to);
        }
    }
    areas
}

/// Frames whose GPU work may overlap. Each has its own instance buffer, so a frame waits
/// only for the frame that used its buffer before (two frames back, normally long done),
/// never for the one just submitted.
pub(crate) const FRAMES_IN_FLIGHT: usize = 2;

/// One frame's instance buffer and the submission that last drew from it.
#[derive(Default)]
struct InstanceSlot {
    buffer: Option<wgpu::Buffer>,
    capacity: usize,
    /// Until a later use of this slot (or a readback) has seen it complete.
    submission: Option<wgpu::SubmissionIndex>,
    /// What that submission samples but others made (GPU layers). Their makers draw into them
    /// again once let go, so not before it has completed.
    held: Vec<Source>,
}

/// The source of a GPU layer ([`bmux_tui::gpu_layer`]).
type Source = std::sync::Arc<dyn std::any::Any + Send + Sync>;

/// Why a surface could not be configured though nothing is wrong with it.
const BUSY: &str = "other work kept the GPU busy while the surface was set up";

/// The window a renderer presents to.
struct WindowSurface {
    surface: bmux_gpu::WindowSurface,
    target: SurfaceTarget,
    /// Whether the surface still has to be configured as the renderer wants it: other threads
    /// kept the device busy.
    outdated: bool,
}

pub(crate) struct Gpu {
    /// `None` for an offscreen renderer (tests): frames render into the retained
    /// composition only.
    window: Option<WindowSurface>,
    /// The device's owner, which hears of its loss.
    context: GpuContext,
    /// Compiled pipelines of earlier starts, if they are to be kept.
    cache: Option<std::sync::Arc<PipelineCacheFile>>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    masks: Atlas,
    colours: Atlas,
    retained: wgpu::Texture,
    /// A second texture like `retained`, for moving bands of it (a texture cannot be copied
    /// onto itself), made when one first does.
    scratch: Option<Scratch>,
    shifts: Vec<Shift>,
    /// When a frame was last drawn.
    drawn: std::time::Instant,
    /// What lies over the output, once there was something.
    overlay: Option<Overlay>,
    /// Whether that differs from what the window shows.
    overlay_moved: bool,
    output: OutputPipeline,
    layout: wgpu::BindGroupLayout,
    retained_valid: bool,
    damage_clip: Option<[f32; 4]>,
    bind: wgpu::BindGroup,
    instances: Vec<Instance>,
    peak: RecentPeak,
    /// One instance buffer per frame that may be in flight, used in turn.
    instance_slots: [InstanceSlot; FRAMES_IN_FLIGHT],
    /// The slot the next frame draws from.
    instance_slot: usize,
    completion_failure: Option<String>,
    /// Frames submitted for output, for tests.
    #[cfg(test)]
    pub(crate) presented: u64,
    /// Times textures, buffers or bind groups were made for pictures and images, for tests.
    #[cfg(test)]
    pub(crate) picture_objects: u64,
    size: PhysicalSize,
    /// Told of each frame right before the surface is.
    before_present: Option<Box<dyn Fn() + Send + Sync>>,
    telemetry: Option<FrameTelemetry>,
    /// While there is telemetry, on a GPU that can time its work.
    timing: Option<GpuTiming>,
    pictures: PictureResources,
    /// Where each run of `instances` is drawn; empty when the whole scene is atlas quads drawn
    /// into the retained composition (a cells-only frame), which keeps that path unchanged.
    segments: Vec<Segment>,
    /// The picture texture quads are being rendered into, with the damage clip it suspends.
    offscreen: Option<Offscreen>,
    /// Large images, each in a texture of its own.
    images: ImageTextures,
    /// Fills textures for them on other threads.
    uploads: std::sync::Arc<Uploads>,
    /// What samples the textures GPU layers brought.
    layer_binds: crate::layers::Binds,
    /// The sources of the layers the frame being drawn shows.
    layer_sources: Vec<Source>,
    /// What shaders draw over the composition; `None` while there are none, and then nothing
    /// here is any different for them.
    shaders: Option<Box<Shaders<Instance>>>,
    /// What the following quads are part of, for shaders that read it by itself.
    part: Option<Layer>,
    /// Empties places of a layer. Made when a shader first reads one.
    erase: Option<wgpu::RenderPipeline>,
}

/// Where one run of the frame's quads is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    /// Atlas quads into the retained composition.
    Scene,
    /// A native picture quad into the retained composition, through the picture draw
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
    /// Samples every mip level (it holds the texture alive too).
    bind: wgpu::BindGroup,
    /// What each level but the first is filtered from.
    mips: Vec<wgpu::BindGroup>,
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
    /// The thread building it, and whether one ever was started.
    building: Option<std::thread::JoinHandle<Option<PicturePipeline>>>,
    prepared: bool,
    textures: crate::native::TextureLru<PictureTexture>,
    /// This frame's draws of pictures and images: what each samples.
    draws: Vec<wgpu::BindGroup>,
    /// Where each shows its texture.
    maps: PictureMaps,
}

impl PictureResources {
    /// Draw the following quads as the frame's picture `draw`, if it can be drawn.
    fn set(&self, pass: &mut wgpu::RenderPass<'_>, draw: usize) -> bool {
        let (Some(pipeline), Some(bind), Some((_, map))) = (
            self.pipeline.as_ref(),
            self.draws.get(draw),
            self.maps.buffer.as_ref(),
        ) else {
            return false;
        };
        pass.set_pipeline(&pipeline.pipeline);
        pass.set_bind_group(0, bind, &[]);
        pass.set_bind_group(1, map, &[(draw * self.maps.stride) as u32]);
        true
    }
}

/// How each of a frame's draws maps frame pixels into its texture, in one uniform buffer that
/// every frame uses again (what a frame writes arrives after the work of those before it).
#[derive(Default)]
struct PictureMaps {
    maps: Vec<[[f32; 4]; 3]>,
    /// Maps lie this far apart.
    stride: usize,
    bytes: Vec<u8>,
    buffer: Option<(wgpu::Buffer, wgpu::BindGroup)>,
}

impl PictureMaps {
    const SIZE: usize = std::mem::size_of::<[[f32; 4]; 3]>();

    /// Bring this frame's maps to the GPU. Returns whether that took a new buffer.
    fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
    ) -> bool {
        if self.maps.is_empty() {
            return false;
        }
        let align = device.limits().min_uniform_buffer_offset_alignment as usize;
        self.stride = Self::SIZE.next_multiple_of(align);
        self.bytes.clear();
        for map in &self.maps {
            self.bytes.extend_from_slice(bytemuck::cast_slice(map));
            self.bytes
                .resize(self.bytes.len().next_multiple_of(self.stride), 0);
        }
        let needed = self.bytes.len() as u64;
        let grow = self
            .buffer
            .as_ref()
            .is_none_or(|(buffer, _)| buffer.size() < needed);
        if grow {
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("picture maps"),
                size: needed.next_power_of_two(),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bind = picture_map_bind(device, layout, &buffer);
            self.buffer = Some((buffer, bind));
        }
        if let Some((buffer, _)) = &self.buffer {
            queue.write_buffer(buffer, 0, &self.bytes);
        }
        grow
    }
}

fn picture_map_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    buffer: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("picture maps"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer,
                offset: 0,
                size: std::num::NonZeroU64::new(PictureMaps::SIZE as u64),
            }),
        }],
    })
}

/// The texture of an image's own (see [`Gpu::image_draw`]): the payload it holds, kept to
/// compare with the next frame's.
struct ImageTexture {
    payload: ImagePayload,
    size: [u32; 2],
    texture: wgpu::Texture,
    bind: wgpu::BindGroup,
    /// The levels it is filtered into for being shown smaller than it is, and what each but the
    /// first is filtered from; empty until it is.
    levels: Vec<wgpu::TextureView>,
    mips: Vec<wgpu::BindGroup>,
    /// Whether the levels past the first are not of its present pixels, and whether they are
    /// needed.
    stale: bool,
    shrunk: bool,
    /// The frame that last drew it.
    used: u64,
    /// Whether the current frame shows it, drawn again or not.
    on_screen: bool,
    /// When a frame last showed it.
    shown: std::time::Instant,
}

impl ImageTexture {
    const fn bytes(&self) -> u64 {
        let bytes = image_bytes(self.size);
        // Every level is a quarter of the one before.
        if self.levels.is_empty() {
            bytes
        } else {
            bytes + bytes / 3
        }
    }
}

impl ImageTexture {
    /// Whether this frame shows levels that are not filtered yet.
    const fn needs_levels(&self) -> bool {
        self.shrunk && self.stale && !self.levels.is_empty()
    }
}

const fn image_bytes([width, height]: [u32; 2]) -> u64 {
    width as u64 * height as u64 * 4
}

/// The textures of images: reused while their payload is unchanged, and rewritten in place when
/// a same-sized image replaces it (an animation, a view redrawn every frame).
struct ImageTextures {
    entries: Vec<ImageTexture>,
    frame: u64,
    /// Textures held at once. A frame showing more draws the rest from the atlas.
    limit: usize,
    /// What RGB pixels are widened in on their way to a texture, and when it was last used.
    staging: Option<(wgpu::Buffer, std::time::Instant)>,
}

impl Default for ImageTextures {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            frame: 0,
            limit: 256,
            staging: None,
        }
    }
}

/// Of images' own textures, whatever the window's.
const IMAGE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
/// Bytes of image textures held at once.
pub(crate) const MAX_IMAGE_TEXTURE_BYTES: u64 = 256 * 1024 * 1024;
/// How long an image's texture is kept after it was last shown, and those that moved rows and
/// RGB pixels pass through after they were last used. Time, not frames: a window that stops
/// changing draws no more of those.
pub(crate) const IDLE_TEXTURE_LIFE: std::time::Duration = std::time::Duration::from_secs(10);

/// Where the pixels of an image that no texture holds yet go.
enum ImageSlot {
    /// Rewrite this same-sized texture in place.
    Reuse(usize),
    /// A new texture, in the place of these least recently shown ones.
    New(Vec<usize>),
}

impl ImageTextures {
    fn find(&self, payload: &ImagePayload, size: [u32; 2]) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.size == size && entry.payload == *payload)
    }

    fn bytes(&self) -> u64 {
        self.entries.iter().map(ImageTexture::bytes).sum()
    }

    fn remove(&mut self, mut indices: Vec<usize>) {
        indices.sort_unstable();
        for index in indices.into_iter().rev() {
            self.entries.swap_remove(index);
        }
    }

    /// Room for an image of `size`, `None` if what is on screen leaves none. A texture on screen
    /// is never taken, though this frame may not draw it again: a later one may, and its pixels
    /// may take a while to decode.
    fn slot(&self, size: [u32; 2]) -> Option<ImageSlot> {
        let free = |entry: &ImageTexture| !entry.on_screen && entry.used != self.frame;
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.size == size && free(entry))
        {
            return Some(ImageSlot::Reuse(index));
        }
        let mut count = self.entries.len() + 1;
        let mut bytes = self.bytes() + image_bytes(size);
        let mut candidates: Vec<usize> = (0..self.entries.len())
            .filter(|index| free(&self.entries[*index]))
            .collect();
        candidates.sort_by_key(|index| std::cmp::Reverse(self.entries[*index].used));
        let mut removed = Vec::new();
        while count > self.limit || bytes > MAX_IMAGE_TEXTURE_BYTES {
            let oldest = candidates.pop()?;
            count -= 1;
            bytes -= self.entries[oldest].bytes();
            removed.push(oldest);
        }
        Some(ImageSlot::New(removed))
    }
}

struct PicturePipeline {
    layout: wgpu::BindGroupLayout,
    map_layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    /// Filters one mip level of a picture texture into the next (a 2x2 box).
    mip_layout: wgpu::BindGroupLayout,
    mip_pipeline: wgpu::RenderPipeline,
    /// The same for images, whose textures have a format of their own.
    image_mip_pipeline: wgpu::RenderPipeline,
}

impl PicturePipeline {
    /// What samples `texture`.
    fn bind(&self, device: &wgpu::Device, texture: &wgpu::TextureView) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("picture"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(texture),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        })
    }

    /// What every level but the first of `levels` is filtered from.
    fn mip_binds(
        &self,
        device: &wgpu::Device,
        levels: &[wgpu::TextureView],
    ) -> Vec<wgpu::BindGroup> {
        let sources = levels.len().saturating_sub(1);
        levels[..sources]
            .iter()
            .map(|level| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("picture mip"),
                    layout: &self.mip_layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(level),
                    }],
                })
            })
            .collect()
    }
}

/// Frame pixel to texture coordinate: `rect` onto the unit square.
fn stretched_over([x, y, width, height]: [f32; 4]) -> [[f32; 4]; 3] {
    [
        [1.0 / width, 0.0, 0.0, 1.0],
        [0.0, 1.0 / height, 0.0, 1.0],
        [-x / width, -y / height, 1.0, 0.0],
    ]
}

fn retained_target(
    device: &wgpu::Device,
    config: &wgpu::SurfaceConfiguration,
    shaders: bool,
) -> wgpu::Texture {
    let plain = [config.format.remove_srgb_suffix()];
    device.create_texture(&wgpu::TextureDescriptor {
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
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        // A texture seen in two formats cannot always be kept compressed: only when needed.
        view_formats: if shaders { &plain } else { &[] },
    })
}

/// The pipeline of the scene's quads.
fn quad_pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    layout: &wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
    blend: wgpu::BlendState,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("terminal quads"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("terminal cells and images"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[Some(Instance::LAYOUT)],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache,
    })
}

/// Draws the retained composition to the surface: texel for pixel, or scaled about its top
/// left corner (see [`Gpu::set_output_scale`]).
struct OutputPipeline {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    /// [`OutputMap`].
    uniform: wgpu::Buffer,
    bind: wgpu::BindGroup,
    scale: f32,
    background: [f32; 4],
    /// The scale last shown.
    shown: f32,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct OutputMap {
    /// What shows past the composition's edges.
    background: [f32; 4],
    /// Composition pixels per surface pixel.
    step: f32,
    padding: [f32; 3],
}

impl OutputPipeline {
    fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        format: wgpu::TextureFormat,
        retained: &wgpu::Texture,
    ) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("retained composition output"),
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
            label: Some("retained composition output"),
            source: wgpu::ShaderSource::Wgsl(OUTPUT_SHADER.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("retained composition output"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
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
            cache,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("scaled composition output"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("composition output map"),
            size: std::mem::size_of::<OutputMap>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind = Self::bind(device, &layout, &sampler, &uniform, retained);
        Self {
            layout,
            pipeline,
            sampler,
            uniform,
            bind,
            scale: 1.0,
            background: [0.0, 0.0, 0.0, 1.0],
            shown: 1.0,
        }
    }

    fn bind(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        uniform: &wgpu::Buffer,
        retained: &wgpu::Texture,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("retained composition output"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(
                        &retained.create_view(&Default::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: uniform.as_entire_binding(),
                },
            ],
        })
    }

    /// What shows `retained`, to be put in `bind`.
    fn bind_to(&self, device: &wgpu::Device, retained: &wgpu::Texture) -> wgpu::BindGroup {
        Self::bind(device, &self.layout, &self.sampler, &self.uniform, retained)
    }

    fn draw(
        &self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        to: &wgpu::TextureView,
        bind: &wgpu::BindGroup,
        over: Option<&Overlay>,
        timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
    ) {
        queue.write_buffer(
            &self.uniform,
            0,
            bytemuck::bytes_of(&OutputMap {
                background: self.background,
                step: 1.0 / self.scale,
                padding: [0.0; 3],
            }),
        );
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("present retained composition"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: to,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            timestamp_writes,
            ..Default::default()
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, bind, &[]);
        pass.draw(0..3, 0..1);
        if let Some(over) = over {
            over.draw(&mut pass);
        }
    }
}

/// The bind group of the scene pipeline: both atlases.
fn atlas_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    masks: &Atlas,
    colours: &Atlas,
) -> wgpu::BindGroup {
    let view = |atlas: &Atlas| {
        atlas.texture.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        })
    };
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("atlases"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view(masks)),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&view(colours)),
            },
        ],
    })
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

impl Drop for Gpu {
    /// Not while a thread is inside the driver, which the process may be about to unload.
    fn drop(&mut self) {
        if let Some(building) = self.pictures.building.take() {
            let _ = building.join();
        }
    }
}

impl Gpu {
    /// Pipelines being built on another thread are done.
    #[cfg(test)]
    pub(crate) fn pipelines_built(&self) -> Option<bool> {
        let building = self.pictures.building.as_ref();
        building.map(std::thread::JoinHandle::is_finished)
    }

    /// Bytes of compiled pipelines an earlier start left.
    pub(crate) fn cached_pipeline_bytes(&self) -> usize {
        self.cache.as_ref().map_or(0, |cache| cache.loaded_bytes())
    }

    pub fn new(
        target: SurfaceTarget,
        size: PhysicalSize,
        (request, cache): (&AdapterRequest, Option<&Path>),
        policy: PresentPolicy,
    ) -> Result<Self, RenderError> {
        let (context, surface) = device::for_window(&target, request)?;
        Self::checked(
            context,
            Some(WindowSurface {
                surface,
                target,
                outdated: false,
            }),
            size,
            cache,
            policy,
        )
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn layers_in_window(&self) -> Option<usize> {
        self.window.as_ref()?.surface.layers_in_window()
    }

    /// A renderer without a window, rendering into its retained composition only (read it
    /// with [`Self::readback`]). For tests and benchmarks: on a device of its own, so that
    /// losing one leaves the others alone.
    pub fn offscreen(
        size: PhysicalSize,
        (request, cache): (&AdapterRequest, Option<&Path>),
    ) -> Result<Self, RenderError> {
        let context = device::own(request)?;
        Self::checked(context, None, size, cache, PresentPolicy::default())
    }

    /// [`Self::with_context`], refusing a renderer whose resources the device rejected.
    fn checked(
        context: GpuContext,
        window: Option<WindowSurface>,
        size: PhysicalSize,
        cache: Option<&Path>,
        policy: PresentPolicy,
    ) -> Result<Self, RenderError> {
        let errors = ErrorScopes::begin(context.device());
        let gpu = Self::with_context(context, window, size, cache, policy)?;
        errors
            .finish()
            .map_or(Ok(gpu), |error| Err(RenderError::Device(error)))
    }

    fn with_context(
        context: GpuContext,
        mut window: Option<WindowSurface>,
        size: PhysicalSize,
        cache: Option<&Path>,
        policy: PresentPolicy,
    ) -> Result<Self, RenderError> {
        let cache_file = cache
            .and_then(|directory| PipelineCacheFile::open(&context, directory, "bterm"))
            .map(std::sync::Arc::new);
        let cache = cache_file.as_deref().map(PipelineCacheFile::cache);
        let adapter = context.adapter();
        let device = context.device().clone();
        let queue = context.queue().clone();
        if !retained_size_allowed(size)
            || size.width > device.limits().max_texture_dimension_2d
            || size.height > device.limits().max_texture_dimension_2d
        {
            return Err(RenderError::Capacity("surface exceeds device limits"));
        }
        let config = if let Some(window) = &mut window {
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
            match surface_setup::configure(&window.surface, &device, &config) {
                Ok(()) => {}
                Err(Refused::Busy) => window.outdated = true,
                Err(Refused::Invalid(error)) => return Err(RenderError::Device(error)),
            }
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
        let array = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("atlases"),
            entries: &[array(0), array(1)],
        });
        let masks = Atlas::new(&device, Bitmap::Mask);
        let colours = Atlas::new(&device, Bitmap::Rgba);
        let bind = atlas_bind(&device, &layout, &masks, &colours);
        let pipeline = quad_pipeline(
            &device,
            cache,
            &layout,
            config.format,
            wgpu::BlendState::ALPHA_BLENDING,
        );
        let retained = retained_target(&device, &config, false);
        let output = OutputPipeline::new(&device, cache, config.format, &retained);
        let uploads = std::sync::Arc::new(Uploads::new(&device, &queue));
        Ok(Self {
            retained,
            scratch: None,
            shifts: Vec::new(),
            drawn: std::time::Instant::now(),
            output,
            overlay: None,
            overlay_moved: false,
            layout,
            retained_valid: false,
            damage_clip: None,
            window,
            context,
            cache: cache_file,
            device,
            queue,
            config,
            pipeline,
            masks,
            colours,
            bind,
            instances: Vec::new(),
            peak: RecentPeak::default(),
            instance_slots: Default::default(),
            instance_slot: 0,
            completion_failure: None,
            #[cfg(test)]
            presented: 0,
            #[cfg(test)]
            picture_objects: 0,
            size,
            before_present: None,
            telemetry: None,
            timing: None,
            pictures: PictureResources::default(),
            images: ImageTextures::default(),
            uploads,
            layer_binds: Default::default(),
            layer_sources: Vec::new(),
            segments: Vec::new(),
            offscreen: None,
            shaders: None,
            part: None,
            erase: None,
        })
    }

    /// Draw `scene` over the composition from now on. Returns whether everything has to be
    /// painted again.
    pub(crate) fn set_shaders(&mut self, scene: Option<ShaderScene>) -> bool {
        let scene = scene.filter(|_| Graph::supported(&self.context));
        let switched = scene.is_some() != self.shaders.is_some();
        match (scene, &mut self.shaders) {
            (None, shaders) => *shaders = None,
            (Some(scene), Some(shaders)) => {
                shaders.moved |= shaders.scene != scene;
                shaders.scene = scene;
            }
            (Some(scene), shaders) => {
                *shaders = Some(Box::new(Shaders::new(&self.context, scene)));
            }
        }
        if switched {
            // Shaders read the composition's sRGB values as they are.
            let errors = self.watch_errors();
            self.replace_retained();
            let _ = self.settle(errors);
        }
        let config = &self.config;
        let device = &self.device;
        let fresh = self
            .shaders
            .as_mut()
            .is_some_and(|shaders| shaders.fit_layers(|_| retained_target(device, config, true)));
        if fresh && self.erase.is_none() {
            let cache = self.cache.as_deref().map(PipelineCacheFile::cache);
            self.erase = Some(quad_pipeline(
                device,
                cache,
                &self.layout,
                config.format,
                wgpu::BlendState::REPLACE,
            ));
        }
        switched || fresh
    }

    /// A composition with nothing in it.
    fn replace_retained(&mut self) {
        self.retained_valid = false;
        self.retained = retained_target(&self.device, &self.config, self.shaders.is_some());
        self.scratch = None;
        self.output.bind = self.output.bind_to(&self.device, &self.retained);
    }

    pub(crate) fn shader_compiler(
        &self,
        built: impl Fn() + Send + 'static,
    ) -> std::io::Result<bmux_shader_graph::Compiler> {
        let cache = self.cache.clone();
        bmux_shader_graph::Compiler::new(self.context.clone(), self.config.format, cache, built)
    }

    pub(crate) fn shaders(&self) -> Option<&Shaders<Instance>> {
        self.shaders.as_deref()
    }

    pub(crate) fn shaders_mut(&mut self) -> Option<&mut Shaders<Instance>> {
        self.shaders.as_deref_mut()
    }

    /// Whether shaders read parts of the composition by themselves.
    pub(crate) fn draws_layers(&self) -> bool {
        self.shaders()
            .is_some_and(|shaders| !shaders.layers.is_empty())
    }

    /// Whether shaders have something new to draw though the composition is as it was.
    pub(crate) fn shaders_moved(&self) -> bool {
        self.shaders().is_some_and(|shaders| shaders.moved)
    }

    /// Say what the following quads are part of.
    pub(crate) const fn set_part(&mut self, part: Option<Layer>) {
        self.part = part;
    }

    /// Begin painting the damage clip's region: its place in every layer is empty.
    pub(crate) fn begin_region(&mut self, region: [f32; 4]) {
        let Some(erased) = self.instance(region, [0.0; 4], SOLID, [0.0; 4], region) else {
            return;
        };
        if let Some(shaders) = &mut self.shaders {
            shaders.damage.add(touched(region));
            for held in &mut shaders.layers {
                held.push(LayerRun::Erase, erased);
            }
        }
    }

    /// Finish the region: what only layers show.
    pub(crate) fn end_region(&mut self) {
        let Some(mut shaders) = self.shaders.take() else {
            return;
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within 0..=255.
        let selected = crate::renderer::linear(
            shaders
                .scene
                .theme
                .selection_background
                .map(|value| (value.clamp(0.0, 1.0) * 255.0).round() as u8),
        );
        for held in &mut shaders.layers {
            let (areas, run, color) = match held.layer {
                Layer::Selection => (&shaders.scene.selection, LayerRun::Atlas, selected),
                Layer::Decorations => (&shaders.scene.content, LayerRun::Erase, [0.0; 4]),
                _ => continue,
            };
            for area in areas {
                if let Some(quad) = self.instance(*area, [0.0; 4], SOLID, color, *area) {
                    held.push(run, quad);
                }
            }
        }
        self.shaders = Some(shaders);
    }

    /// Put the layers' quads behind the scene's. Returns where each layer's start.
    fn gather_layers(&mut self) -> Vec<usize> {
        let Some(shaders) = &mut self.shaders else {
            return Vec::new();
        };
        shaders
            .layers
            .iter_mut()
            .map(|held| {
                let base = self.instances.len();
                self.instances.extend_from_slice(&held.quads);
                base
            })
            .collect()
    }

    /// Draw each layer into its texture.
    fn encode_layers(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        buffer: &wgpu::Buffer,
        bases: &[usize],
    ) {
        let (Some(shaders), Some(erase)) = (&mut self.shaders, &self.erase) else {
            return;
        };
        for (held, base) in shaders.layers.iter_mut().zip(bases) {
            if held.quads.is_empty() && held.drawn {
                continue;
            }
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(held.layer.name()),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &held.texture.create_view(&Default::default()),
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: if held.drawn {
                            wgpu::LoadOp::Load
                        } else {
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                        },
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            held.drawn = true;
            pass.set_vertex_buffer(0, buffer.slice(..));
            for (range, run) in held.ranges(*base) {
                match run {
                    LayerRun::Erase => {
                        pass.set_pipeline(erase);
                        pass.set_bind_group(0, &self.bind, &[]);
                    }
                    LayerRun::Atlas => {
                        pass.set_pipeline(&self.pipeline);
                        pass.set_bind_group(0, &self.bind, &[]);
                    }
                    LayerRun::Picture(draw) => {
                        if !self.pictures.set(&mut pass, draw) {
                            continue;
                        }
                    }
                }
                pass.draw(0..6, range);
            }
        }
    }

    /// Record the shaders over the finished composition.
    fn encode_shaders(&mut self, encoder: &mut wgpu::CommandEncoder) {
        let Some(shaders) = &mut self.shaders else {
            return;
        };
        let shown = shaders.encode(encoder, &self.retained);
        let held = shaders.shown.take();
        shaders.shown = shown.map(|shown| match held {
            Some(held) if held.0 == shown.texture => held,
            _ => {
                let bind = self.output.bind_to(&self.device, &shown.texture);
                (shown.texture, bind)
            }
        });
    }

    /// What the window shows: the shaders' result, or the composition.
    fn shown(&self) -> (&wgpu::Texture, &wgpu::BindGroup) {
        self.shaders()
            .and_then(|shaders| shaders.shown.as_ref())
            .map_or((&self.retained, &self.output.bind), |(texture, bind)| {
                (texture, bind)
            })
    }

    /// The window's picture with its shaders, as [`Self::readback`] gives it without.
    pub fn shown_readback(&self) -> Result<Vec<u8>, RenderError> {
        self.read_texture(self.shown().0)
    }
    #[cfg(test)]
    pub(crate) const fn times_itself(&self) -> bool {
        self.timing.is_some()
    }

    /// The device it draws with.
    pub(crate) const fn context(&self) -> &GpuContext {
        &self.context
    }

    /// Start collecting what the device rejects of this thread's work, for [`Self::settle`].
    pub(crate) fn watch_errors(&self) -> ErrorScopes {
        ErrorScopes::begin(&self.device)
    }

    /// End `errors`: anything rejected leaves this renderer unusable, as what it holds may be
    /// broken.
    pub(crate) fn settle(&mut self, errors: ErrorScopes) -> Result<(), RenderError> {
        if let Some(error) = errors.finish() {
            self.unusable(&error);
        }
        self.check_failure()
    }

    /// Configure the window's surface again, as `config` says. What goes wrong is kept for the
    /// next frame to report, or to do again.
    fn configure_surface(&mut self) {
        let errors = self.watch_errors();
        let Some(window) = &mut self.window else {
            return;
        };
        let configured = surface_setup::configure(&window.surface, &self.device, &self.config);
        window.outdated = configured == Err(Refused::Busy);
        if let Err(Refused::Invalid(error)) = configured {
            self.unusable(&error);
        }
        let _ = self.settle(errors);
    }

    fn unusable(&mut self, error: &str) {
        self.completion_failure.get_or_insert_with(|| {
            format!("GPU validation failed; renderer must be recreated: {error}")
        });
    }

    fn check_failure(&self) -> Result<(), RenderError> {
        if let Some(error) = &self.completion_failure {
            return Err(RenderError::Device(error.clone()));
        }
        if self.context.is_lost() {
            return Err(RenderError::Device(format!(
                "device lost: {}",
                self.context.lost_reason().unwrap_or_default()
            )));
        }
        Ok(())
    }
    /// Wait (bounded) for the GPU work that last used this frame's instance buffer: the frame
    /// before last, so the previous frame's work goes on overlapping this one's encoding. A
    /// timeout or failure leaves completion uncertain, which is sticky (see
    /// [`require_completion`]).
    fn await_slot(&mut self) -> Result<(), RenderError> {
        let Some(submission) = self.instance_slots[self.instance_slot].submission.take() else {
            return self.check_failure();
        };
        let waited = self.device.poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(COMPLETION_TIMEOUT),
        });
        if let Err(error) = &waited {
            // The next renderer must not get this device again.
            self.context
                .abandon(&format!("it did not finish a frame: {error}"));
        }
        require_completion(
            waited.map(|_| ()).map_err(|error| error.to_string()),
            &mut self.completion_failure,
        )?;
        self.instance_slots[self.instance_slot].held.clear();
        self.check_failure()
    }

    /// The instance slot each frame drew from and whether its submission is still tracked,
    /// for tests.
    #[cfg(test)]
    pub(crate) fn instance_slots_in_use(&self) -> (usize, [bool; FRAMES_IN_FLIGHT]) {
        (
            self.instance_slot,
            std::array::from_fn(|slot| self.instance_slots[slot].submission.is_some()),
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
            let errors = self.watch_errors();
            self.retained_valid = false;
            self.config.width = size.width;
            self.config.height = size.height;
            self.replace_retained();
            if let Some(shaders) = &mut self.shaders {
                shaders.layers.clear();
                shaders.moved = true;
                let (device, config) = (&self.device, &self.config);
                shaders.fit_layers(|_| retained_target(device, config, true));
            }
            // Kept for the next frame to report.
            let _ = self.settle(errors);
            self.configure_surface();
        }
    }
    pub fn presentation_config(&self) -> (u32, u32) {
        (
            self.config.present_mode as u32,
            self.config.desired_maximum_frame_latency,
        )
    }
    pub fn set_before_present(&mut self, notify: Box<dyn Fn() + Send + Sync>) {
        self.before_present = Some(notify);
    }
    /// Whether frames presented faster than the display shows them replace one another.
    pub fn replaces_frames(&self) -> bool {
        self.config.present_mode == wgpu::PresentMode::Mailbox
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
    /// Whether this frame failed on an atlas full of bitmaps other frames drew, which the next
    /// [`Self::begin`] empties: drawing the frame again then can succeed.
    pub const fn atlas_evictable(&self) -> bool {
        self.masks.allocator.evictable() || self.colours.allocator.evictable()
    }
    /// Give back textures not used for [`IDLE_TEXTURE_LIFE`] by `now`, and atlases grown past
    /// their first size once nothing was drawn for as long (their bitmaps are uploaded again
    /// from the raster caches). Returns when the next is due, if any is held.
    pub(crate) fn release_idle(&mut self, now: std::time::Instant) -> Option<std::time::Instant> {
        let due = |used: std::time::Instant| used + IDLE_TEXTURE_LIFE;
        self.images
            .entries
            .retain(|entry| entry.on_screen || due(entry.shown) > now);
        self.images.staging.take_if(|(_, used)| due(*used) <= now);
        self.scratch.take_if(|scratch| due(scratch.used) <= now);
        let large = [&self.masks, &self.colours].map(|atlas| atlas.allocator.large());
        let atlases = large.contains(&true).then(|| due(self.drawn));
        let atlases = if atlases.is_some_and(|due| due <= now) {
            for (atlas, _) in [&mut self.masks, &mut self.colours]
                .into_iter()
                .zip(large)
                .filter(|(_, large)| *large)
            {
                atlas.allocator.clear();
                atlas.resize(&self.device, &self.queue, false);
            }
            self.bind = atlas_bind(&self.device, &self.layout, &self.masks, &self.colours);
            None
        } else {
            atlases
        };
        let images = self
            .images
            .entries
            .iter()
            .filter(|entry| !entry.on_screen)
            .map(|entry| due(entry.shown));
        let staging = self.images.staging.iter().map(|(_, used)| due(*used));
        let staging = staging.chain(self.uploads.release_idle(now));
        let scratch = self.scratch.iter().map(|scratch| due(scratch.used));
        let shaders = self.shaders.as_mut();
        let scratch = scratch.chain(shaders.and_then(|shaders| shaders.graph.release_idle(now)));
        images.chain(staging).chain(scratch).chain(atlases).min()
    }
    /// The sides of the glyph and the colour atlas, in texels.
    #[cfg(test)]
    pub(crate) const fn atlas_sides(&self) -> [u32; 2] {
        [self.masks.size.0, self.colours.size.0]
    }
    /// Forget every glyph bitmap (their sizes changed) and give back their memory.
    pub(crate) fn clear_glyphs(&mut self) {
        self.masks.allocator.clear();
    }
    pub fn begin_telemetry(&mut self, enabled: bool) {
        self.telemetry = enabled.then(FrameTelemetry::default);
        if !enabled {
            self.timing = None;
        } else if self.timing.is_none() {
            self.timing = GpuTiming::new(&self.context);
        }
    }
    pub fn frame_telemetry(&self) -> FrameTelemetry {
        self.telemetry.unwrap_or_default()
    }
    pub fn set_damage_clip(&mut self, clip: [f32; 4]) {
        self.damage_clip = Some(clip);
    }
    pub fn begin(&mut self) {
        self.damage_clip = None;
        self.instances.clear();
        self.shifts.clear();
        self.segments.clear();
        self.offscreen = None;
        self.pictures.draws.clear();
        self.pictures.maps.maps.clear();
        self.pictures.textures.begin_frame();
        self.images.frame += 1;
        self.part = None;
        if let Some(shaders) = &mut self.shaders {
            shaders.damage = Default::default();
            for held in &mut shaders.layers {
                held.quads.clear();
                held.runs.clear();
            }
        }
        self.layer_binds.begin_frame();
        self.layer_sources.clear();
        if let Some(timing) = &mut self.timing {
            timing.begin();
        }
        // Completion uncertainty forbids *all* resource reuse, including atlas reset.
        if self.check_failure().is_err() {
            return;
        }
        let now = std::time::Instant::now();
        let _ = self.release_idle(now);
        self.drawn = now;
        self.masks.allocator.begin();
        self.colours.allocator.begin();
        let masks = self.masks.resize(&self.device, &self.queue, false);
        if self.colours.resize(&self.device, &self.queue, false) || masks {
            self.bind = atlas_bind(&self.device, &self.layout, &self.masks, &self.colours);
        }
    }
    /// Make sure the atlas of `kind` holds the bitmap `pixels` of `size` at `slot`, uploading
    /// it only when it does not already.
    pub(crate) fn admit(
        &mut self,
        kind: Bitmap,
        slot: &mut Slot,
        size: [u32; 2],
        pixels: &[u8],
    ) -> Result<(), RenderError> {
        let atlas = match kind {
            Bitmap::Mask => &mut self.masks,
            Bitmap::Rgba => &mut self.colours,
        };
        if atlas.allocator.holds(slot, size) {
            return Ok(());
        }
        let [width, height] = size;
        let bytes = u64::from(width) * u64::from(height) * u64::from(kind.texel_bytes());
        if bytes == 0 || pixels.len() as u64 != bytes {
            return Err(RenderError::Capacity(
                "invalid atlas bitmap: expected bounded nonzero dimensions",
            ));
        }
        let placed = loop {
            if let Some(placed) = atlas.allocator.allocate(width, height) {
                break placed;
            }
            if !atlas.allocator.grow(width, height) {
                return Err(RenderError::Capacity(if atlas.allocator.evictable() {
                    "atlas full of unused bitmaps; emptied for the next frame"
                } else {
                    "frame bitmap set exceeds bounded atlas capacity"
                }));
            }
        };
        if atlas.resize(&self.device, &self.queue, true) {
            self.bind = atlas_bind(&self.device, &self.layout, &self.masks, &self.colours);
        }
        *slot = placed;
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.atlas_upload_count += 1;
            telemetry.atlas_upload_bytes += bytes;
        }
        let atlas = match kind {
            Bitmap::Mask => &self.masks,
            Bitmap::Rgba => &self.colours,
        };
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &atlas.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: u32::from(placed.origin[0]),
                    y: u32::from(placed.origin[1]),
                    z: u32::from(placed.layer),
                },
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * kind.texel_bytes()),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        Ok(())
    }

    /// Fill `rect` with `color` inside `clip`.
    pub fn quad(
        &mut self,
        rect: [f32; 4],
        color: [f32; 4],
        clip: [f32; 4],
    ) -> Result<(), RenderError> {
        self.push(rect, [0.0; 4], SOLID, color, clip)
    }

    /// Draw the bitmap at `slot` over `rect` inside `clip`: `texels` of it (x, y, width and
    /// height within the bitmap), multiplied by `color`.
    pub(crate) fn bitmap(
        &mut self,
        rect: [f32; 4],
        (kind, slot): (Bitmap, Slot),
        texels: [f32; 4],
        color: [f32; 4],
        clip: [f32; 4],
    ) -> Result<(), RenderError> {
        let kind = match kind {
            Bitmap::Mask => MASK,
            Bitmap::Rgba => RGBA,
        };
        let texels = [
            f32::from(slot.origin[0]) + texels[0],
            f32::from(slot.origin[1]) + texels[1],
            texels[2],
            texels[3],
        ];
        self.push(rect, texels, kind | u32::from(slot.layer) << 8, color, clip)
    }

    /// A quad cut to `clip` and the damage clip, if any of it is left.
    fn instance(
        &self,
        rect: [f32; 4],
        texels: [f32; 4],
        paint: u32,
        color: [f32; 4],
        clip: [f32; 4],
    ) -> Option<Instance> {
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
            return None;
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
            return None;
        }
        let across = |px: f32| px / target_width * 2.0 - 1.0;
        let down = |py: f32| 1.0 - py / target_height * 2.0;
        let [u, v, tw, th] = texels;
        Some(Instance {
            rect: [across(left), down(top), across(right), down(bottom)],
            texels: [
                u + (left - x) / w * tw,
                v + (top - y) / h * th,
                u + (right - x) / w * tw,
                v + (bottom - y) / h * th,
            ],
            color: color.map(unorm16),
            paint,
        })
    }

    fn push(
        &mut self,
        rect: [f32; 4],
        texels: [f32; 4],
        paint: u32,
        color: [f32; 4],
        clip: [f32; 4],
    ) -> Result<(), RenderError> {
        let Some(instance) = self.instance(rect, texels, paint, color, clip) else {
            return Ok(());
        };
        if self.instances.len() == self.instances.capacity() {
            let capacity = instance_capacity(self.instances.len() + 1, self.instances.len(), 0)?;
            self.instances
                .reserve_exact(capacity - self.instances.len());
            if let Some(telemetry) = &mut self.telemetry {
                telemetry.cpu_vertex_allocations += 1;
                telemetry.cpu_vertex_allocation_bytes +=
                    (capacity * std::mem::size_of::<Instance>()) as u64;
            }
        }
        self.instances.push(instance);
        if let (Some(shaders), Some(part), None) = (&mut self.shaders, self.part, &self.offscreen) {
            let run = match self.segments.last().map(|segment| segment.target) {
                Some(Target::Picture(draw)) => LayerRun::Picture(draw),
                _ => LayerRun::Atlas,
            };
            for held in &mut shaders.layers {
                if held.takes(part) {
                    held.push(run, instance);
                }
            }
        }
        Ok(())
    }

    /// Move bands of the retained composition before this frame's quads are drawn over it. All
    /// are read before any is written.
    pub(crate) fn shift_retained(&mut self, shifts: Vec<Shift>) {
        if let Some(shaders) = &mut self.shaders {
            for shift in &shifts {
                shaders
                    .damage
                    .add(Rect::new(shift.x, shift.to, shift.width, shift.height));
            }
        }
        self.shifts = shifts;
    }

    /// Show the composition `scale` times its size (about the top left corner, filtered) until
    /// the next change, with `background` past its edges. One shows it texel for pixel.
    pub(crate) fn set_output_scale(&mut self, scale: f32, background: [f32; 4]) {
        self.output.scale = scale;
        self.output.background = background;
    }
    pub(crate) const fn output_scale(&self) -> f32 {
        self.output.scale
    }
    /// Whether the window shows the last presented frame at the scale asked for.
    pub(crate) fn output_current(&self) -> bool {
        self.retained_valid && self.output.shown == self.output.scale && !self.overlay_moved
    }

    /// Lay `label` over what the window shows from the next frame on, or nothing.
    pub(crate) fn set_label(
        &mut self,
        raster: &mut crate::text::TextRasterizer,
        label: Option<&crate::label::Label>,
        look: (f32, [[u8; 3]; 2]),
    ) -> Result<(Option<[f32; 4]>, bool), crate::text::TextError> {
        let Some(label) = label else {
            self.overlay_moved |= self.overlay.as_mut().is_some_and(Overlay::clear);
            return Ok((None, self.overlay_moved));
        };
        let overlay = self.overlay.get_or_insert_with(|| {
            let cache = self.cache.as_ref().map(|file| file.cache());
            Overlay::new(&self.device, cache, self.config.format)
        });
        let window = [self.config.width, self.config.height];
        let (area, moved) =
            overlay.set((&self.device, &self.queue), raster, label, look, window)?;
        self.overlay_moved |= moved;
        Ok((Some(area), self.overlay_moved))
    }

    /// The most cells whose quads fit one buffer of the device.
    pub(crate) fn most_cells(&self) -> usize {
        let instances =
            self.device.limits().max_buffer_size / std::mem::size_of::<Instance>() as u64;
        // A cell's background, its letter and two lines through it.
        usize::try_from(instances)
            .unwrap_or(usize::MAX)
            .min(MAX_INSTANCES)
            / 4
    }

    /// Record the frame's moves of the retained composition.
    fn encode_shifts(&mut self, encoder: &mut wgpu::CommandEncoder) {
        if self.shifts.is_empty() {
            return;
        }
        let scratch = self.scratch.get_or_insert_with(|| {
            let texture = retained_target(&self.device, &self.config, self.shaders.is_some());
            Scratch {
                bind: self.output.bind_to(&self.device, &texture),
                texture,
                used: std::time::Instant::now(),
            }
        });
        scratch.used = std::time::Instant::now();
        let (width, height) = (self.config.width, self.config.height);
        let mut copy =
            |from: &wgpu::Texture, from_y: u32, to: &wgpu::Texture, to_y, shift: &Shift| {
                let at = |texture, y| wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: shift.x,
                        y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                };
                encoder.copy_texture_to_texture(
                    at(from, from_y),
                    at(to, to_y),
                    wgpu::Extent3d {
                        width: shift.width,
                        height: shift.height,
                        depth_or_array_layers: 1,
                    },
                );
            };
        self.shifts.retain(|shift| {
            shift.width > 0
                && shift.height > 0
                && shift.x + shift.width <= width
                && shift.from.max(shift.to) + shift.height <= height
        });
        let moved: u64 = self
            .shifts
            .iter()
            .map(|shift| u64::from(shift.width) * u64::from(shift.height))
            .sum();
        // Either the moved bands pass through the other texture and back, or everything is
        // copied to it once and it takes over: whichever copies less.
        if moved * 2 > u64::from(width) * u64::from(height) {
            for area in still_areas(&self.shifts, width, height) {
                copy(&self.retained, area.from, &scratch.texture, area.to, &area);
            }
            for shift in &self.shifts {
                copy(
                    &self.retained,
                    shift.from,
                    &scratch.texture,
                    shift.to,
                    shift,
                );
            }
            std::mem::swap(&mut self.retained, &mut scratch.texture);
            std::mem::swap(&mut self.output.bind, &mut scratch.bind);
        } else {
            for shift in &self.shifts {
                copy(
                    &self.retained,
                    shift.from,
                    &scratch.texture,
                    shift.from,
                    shift,
                );
            }
            for shift in &self.shifts {
                copy(
                    &scratch.texture,
                    shift.from,
                    &self.retained,
                    shift.to,
                    shift,
                );
            }
        }
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.moved_pixels += moved;
        }
    }
    /// Start drawing the following quads into `target`.
    fn switch_target(&mut self, target: Target) -> Result<(), RenderError> {
        let start = u32::try_from(self.instances.len())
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
            return Err(RenderError::Capacity(
                "native picture segment budget exhausted",
            ));
        }
        self.segments.push(Segment { start, target });
        Ok(())
    }

    fn ensure_picture_pipeline(&mut self) {
        if self.pictures.pipeline.is_some() {
            return;
        }
        // Being built, it is waited for: that takes no longer than building it here.
        let built = self
            .pictures
            .building
            .take()
            .and_then(|building| building.join().ok().flatten());
        self.pictures.pipeline = Some(built.unwrap_or_else(|| {
            let cache = self.cache.as_deref().map(PipelineCacheFile::cache);
            picture_pipeline(&self.device, cache, self.config.format)
        }));
    }

    /// Build what pictures and images need on another thread, so that the first of them does not
    /// hold up its frame, and save the pipeline cache for the next start.
    fn prepare_pictures(&mut self) {
        let Some(cache) = self.cache.clone() else {
            return;
        };
        if self.pictures.prepared {
            return;
        }
        self.pictures.prepared = true;
        let build = self.pictures.pipeline.is_none();
        let (device, format) = (self.device.clone(), self.config.format);
        // Without a thread the first picture builds it, and nothing is saved.
        self.pictures.building = std::thread::Builder::new()
            .name("bterm-pipelines".into())
            .spawn(move || {
                let errors = ErrorScopes::begin(&device);
                let pipeline =
                    build.then(|| picture_pipeline(&device, Some(cache.cache()), format));
                let failed = errors.finish().is_some();
                // Only the next start is slower without it.
                let _ = cache.save();
                pipeline.filter(|_| !failed)
            })
            .ok();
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
        self.ensure_picture_pipeline();
        let device = &self.device;
        let format = self.config.format;
        let pipeline = self.pictures.pipeline.as_ref()?;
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
            let levels = level_views(&texture);
            PictureTexture {
                bind: pipeline.bind(device, &texture.create_view(&Default::default())),
                mips: pipeline.mip_binds(device, &levels),
                levels,
                size,
            }
        })?;
        #[cfg(test)]
        {
            self.picture_objects += u64::from(used.fresh);
        }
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

    /// A draw of picture texture `id` through `uv_map` (frame pixel to texture coordinate, see
    /// `native::uv_map`); quads drawn after [`Self::use_picture`] with it sample the picture
    /// there.
    pub(crate) fn picture_draw(
        &mut self,
        id: u64,
        uv_map: [[f32; 4]; 3],
    ) -> Result<usize, RenderError> {
        self.check_failure()?;
        let texture = self.pictures.textures.get(id);
        let bind = texture
            .map(|texture| texture.bind.clone())
            .ok_or_else(|| RenderError::Device("native picture texture missing".into()))?;
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.native_picture_draws += 1;
        }
        Ok(self.push_draw(bind, uv_map))
    }

    fn push_draw(&mut self, bind: wgpu::BindGroup, uv_map: [[f32; 4]; 3]) -> usize {
        self.pictures.draws.push(bind);
        self.pictures.maps.maps.push(uv_map);
        self.pictures.draws.len() - 1
    }

    /// What fills textures for images on other threads.
    pub(crate) fn uploads(&self) -> std::sync::Arc<Uploads> {
        std::sync::Arc::clone(&self.uploads)
    }

    /// Which image textures the frame about to be drawn shows, by the payload they hold.
    pub(crate) fn note_images_on_screen(&mut self, shows: impl Fn(&ImagePayload) -> bool) {
        let now = std::time::Instant::now();
        for entry in &mut self.images.entries {
            let on_screen = shows(&entry.payload);
            if entry.on_screen || on_screen {
                entry.shown = now;
            }
            entry.on_screen = on_screen;
        }
    }

    /// A draw of the image `payload` over `rect` (frame pixels) through the picture
    /// pipeline: sampled per pixel with linear filtering from a texture of its own, at the
    /// image's own resolution. `pixels` gives its texels when no texture holds them, given whether
    /// it is shown smaller than it is. `None` when the images on screen leave no room for it (the
    /// caller draws it through the atlas).
    pub(crate) fn image_draw<'a>(
        &mut self,
        payload: &ImagePayload,
        size: [u32; 2],
        rect: [f32; 4],
        pixels: impl FnOnce(bool) -> Result<Texels<'a>, RenderError>,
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
        // By more than a little, linear filtering alone misses pixels, and they flicker as the
        // image moves or changes. Then it is filtered into smaller levels first.
        let below =
            |share: f32| rect[2] < size[0] as f32 * share || rect[3] < size[1] as f32 * share;
        let small = below(0.9);
        let index = if let Some(index) = self.images.find(payload, size) {
            index
        } else {
            if self.images.bytes() + image_bytes(size) + self.uploads.kept_bytes()
                > MAX_IMAGE_TEXTURE_BYTES
            {
                self.uploads.forget_kept();
            }
            let Some(slot) = self.images.slot(size) else {
                return Ok(None);
            };
            // Had before any texture claims the payload: a failed decode leaves no entry that
            // would match it next frame with nothing uploaded.
            let texels = pixels(small)?;
            if texels.count() != size[0] as usize * size[1] as usize {
                return Err(RenderError::Image("decoded image size mismatch".into()));
            }
            let (index, held) = match (slot, texels) {
                (slot, Texels::Texture(texture)) => {
                    (self.adopt_image(slot, payload, texture)?, None)
                }
                (ImageSlot::Reuse(index), texels) => (index, Some(texels)),
                (ImageSlot::New(removed), texels) => {
                    self.images.remove(removed);
                    let Some(pipeline) = &self.pictures.pipeline else {
                        return Err(RenderError::Device("picture pipeline missing".into()));
                    };
                    let texture = new_image_texture(&self.device, size, small);
                    let entry = image_entry(&self.device, pipeline, payload, texture, frame);
                    #[cfg(test)]
                    {
                        self.picture_objects += 1;
                    }
                    self.images.entries.push(entry);
                    (self.images.entries.len() - 1, Some(texels))
                }
            };
            if let Some(texels) = held {
                self.images.entries[index].payload = payload.clone();
                if let Err(error) = self.upload_image(index, &texels) {
                    self.images.entries.swap_remove(index);
                    return Err(error);
                }
            }
            index
        };
        if small && self.images.entries[index].levels.is_empty() {
            self.add_image_levels(index)?;
        }
        let entry = &mut self.images.entries[index];
        entry.shrunk |= below(1.0);
        entry.used = frame;
        entry.on_screen = true;
        entry.shown = std::time::Instant::now();
        let bind = entry.bind.clone();
        Ok(Some(self.push_draw(bind, stretched_over(rect))))
    }

    /// Draw `payload` from `texture`, which another thread filled, in the place of `slot`: which
    /// image texture it now is. The one it replaces is kept for the next image.
    fn adopt_image(
        &mut self,
        slot: ImageSlot,
        payload: &ImagePayload,
        texture: wgpu::Texture,
    ) -> Result<usize, RenderError> {
        let Some(pipeline) = &self.pictures.pipeline else {
            return Err(RenderError::Device("picture pipeline missing".into()));
        };
        let entry = image_entry(&self.device, pipeline, payload, texture, self.images.frame);
        #[cfg(test)]
        {
            self.picture_objects += 1;
        }
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.atlas_upload_count += 1;
            telemetry.atlas_upload_bytes += image_bytes(entry.size);
        }
        Ok(match slot {
            ImageSlot::Reuse(index) => {
                let last = std::mem::replace(&mut self.images.entries[index], entry);
                self.uploads.keep(last.texture);
                index
            }
            ImageSlot::New(removed) => {
                self.images.remove(removed);
                self.images.entries.push(entry);
                self.images.entries.len() - 1
            }
        })
    }

    /// A draw of `shared`, a texture of this context someone else made, over `rect` (frame
    /// pixels). `source` holds it and is held until the GPU has drawn the frame.
    pub(crate) fn layer_draw(
        &mut self,
        shared: &bmux_gpu::SharedTexture,
        source: &Source,
        rect: [f32; 4],
    ) -> Result<usize, RenderError> {
        self.check_failure()?;
        self.ensure_picture_pipeline();
        let Some(pipeline) = &self.pictures.pipeline else {
            return Err(RenderError::Device("picture pipeline missing".into()));
        };
        let (bind, _made) = self
            .layer_binds
            .get(&shared.view, |view| pipeline.bind(&self.device, view));
        #[cfg(test)]
        {
            self.picture_objects += u64::from(_made);
        }
        self.layer_sources.push(std::sync::Arc::clone(source));
        Ok(self.push_draw(bind, stretched_over(rect)))
    }

    /// Give image texture `index`, shown smaller than it is for the first time, its mip levels.
    fn add_image_levels(&mut self, index: usize) -> Result<(), RenderError> {
        let Some(pipeline) = &self.pictures.pipeline else {
            return Err(RenderError::Device("picture pipeline missing".into()));
        };
        let entry = &mut self.images.entries[index];
        let larger = image_entry(
            &self.device,
            pipeline,
            &entry.payload,
            new_image_texture(&self.device, entry.size, true),
            entry.used,
        );
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_texture(
            entry.texture.as_image_copy(),
            larger.texture.as_image_copy(),
            wgpu::Extent3d {
                width: entry.size[0],
                height: entry.size[1],
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([encoder.finish()]);
        *entry = larger;
        #[cfg(test)]
        {
            self.picture_objects += 1;
        }
        Ok(())
    }

    /// Fill image texture `index`. The pixels are read once, straight from where they are.
    fn upload_image(&mut self, index: usize, texels: &Texels<'_>) -> Result<(), RenderError> {
        let entry = &mut self.images.entries[index];
        entry.stale = true;
        let [width, height] = entry.size;
        let extent = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let target = wgpu::TexelCopyTextureInfo {
            texture: &entry.texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        };
        match texels {
            Texels::Texture(_) => {
                return Err(RenderError::Device("an image already in a texture".into()));
            }
            Texels::Rgba(rgba) => self.queue.write_texture(
                target,
                rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
                extent,
            ),
            Texels::Rgb(rgb) => {
                let stride = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
                let bytes = u64::from(stride) * u64::from(height);
                let staging = match self.images.staging.take() {
                    Some((staging, _)) if staging.size() >= bytes => staging,
                    _ => self.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("image pixels"),
                        size: bytes,
                        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
                        mapped_at_creation: false,
                    }),
                };
                let mut view = std::num::NonZeroU64::new(bytes)
                    .and_then(|bytes| self.queue.write_buffer_with(&staging, 0, bytes))
                    .ok_or_else(|| RenderError::Device("no memory for an image's pixels".into()))?;
                let stride_bytes = stride as usize;
                let mut row = vec![0; stride_bytes];
                for (index, pixels) in rgb.chunks_exact(width as usize * 3).enumerate() {
                    widen(pixels, &mut row);
                    let start = index * stride_bytes;
                    view.slice(start..start + stride_bytes)
                        .copy_from_slice(&row);
                }
                drop(view);
                let mut encoder = self.device.create_command_encoder(&Default::default());
                encoder.copy_buffer_to_texture(
                    wgpu::TexelCopyBufferInfo {
                        buffer: &staging,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(stride),
                            rows_per_image: Some(height),
                        },
                    },
                    target,
                    extent,
                );
                // At once, not with the frame, which may yet fail: the texture would claim
                // pixels it never got.
                self.queue.submit([encoder.finish()]);
                self.images.staging = Some((staging, std::time::Instant::now()));
            }
        }
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.atlas_upload_count += 1;
            telemetry.atlas_upload_bytes += image_bytes([width, height]);
        }
        Ok(())
    }

    /// Hold at most `limit` image textures from now on.
    #[cfg(test)]
    pub(crate) fn limit_image_textures(&mut self, limit: usize) {
        self.images.entries.clear();
        self.images.limit = limit;
    }

    #[cfg(test)]
    pub(crate) fn holds_image(&self, payload: &ImagePayload) -> bool {
        let entries = &self.images.entries;
        entries.iter().any(|entry| entry.payload == *payload)
    }

    /// How many images hold a texture of their own.
    #[cfg(test)]
    pub(crate) fn image_texture_count(&self) -> usize {
        self.images.entries.len()
    }

    /// Draw the following quads as the picture or image of `draw`.
    pub(crate) fn use_picture(&mut self, draw: usize) -> Result<(), RenderError> {
        self.switch_target(Target::Picture(draw))
    }

    /// Draw the following quads from the atlas again.
    pub(crate) fn use_scene(&mut self) -> Result<(), RenderError> {
        if self.segments.is_empty() {
            return Ok(());
        }
        self.switch_target(Target::Scene)
    }

    /// How many quad runs the last frame split into (none: the single atlas draw).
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
        self.read_texture(&self.retained)
    }

    #[cfg(test)]
    pub(crate) const fn target_format(&self) -> wgpu::TextureFormat {
        self.config.format
    }
    /// What a window would show of the retained composition, for tests.
    #[cfg(test)]
    pub(crate) fn output_readback(&self) -> Result<Vec<u8>, RenderError> {
        let shown = retained_target(&self.device, &self.config, false);
        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.output.draw(
            &self.queue,
            &mut encoder,
            &shown.create_view(&Default::default()),
            self.shown().1,
            self.overlay.as_ref(),
            None,
        );
        self.queue.submit([encoder.finish()]);
        self.read_texture(&shown)
    }

    fn read_texture(&self, texture: &wgpu::Texture) -> Result<Vec<u8>, RenderError> {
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
                texture,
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

    /// Submit the frame and show it. `errors` has watched the frame since before its first
    /// resource ([`Self::watch_errors`]) and ends once its commands are submitted.
    pub fn present(&mut self, errors: &mut Option<ErrorScopes>) -> Result<(), RenderError> {
        self.check_failure()?;
        if !retained_size_allowed(self.size)
            || self.size.width > self.device.limits().max_texture_dimension_2d
            || self.size.height > self.device.limits().max_texture_dimension_2d
        {
            return Err(RenderError::Capacity("surface exceeds device limits"));
        }
        if self.size.is_empty() {
            return Err(RenderError::Suspended);
        }
        if self.window.as_ref().is_some_and(|window| window.outdated) {
            self.configure_surface();
            self.check_failure()?;
            if self.window.as_ref().is_some_and(|window| window.outdated) {
                return Err(RenderError::Surface(BUSY.into()));
            }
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
                self.configure_surface();
                return Err(RenderError::Surface(
                    "surface outdated; reconfigured".into(),
                ));
            }
            Some(wgpu::CurrentSurfaceTexture::Lost) => {
                if let Some(window) = &mut self.window {
                    window.surface = self
                        .context
                        .instance()
                        .create_surface(window.target.clone())
                        .map(bmux_gpu::WindowSurface::new)
                        .map_err(|error| RenderError::Surface(error.to_string()))?;
                }
                self.configure_surface();
                return Err(RenderError::Surface("surface lost; recreated".into()));
            }
            Some(wgpu::CurrentSurfaceTexture::Occluded) => return Err(RenderError::Covered),
            Some(status) => {
                return Err(RenderError::Surface(format!(
                    "surface acquisition: {status:?}"
                )));
            }
        };
        // The GPU work that last used this frame's instance buffer (two frames back), waited
        // for here rather than before presenting it: by now it has normally finished, and the
        // previous frame's work still overlaps this one.
        let wait_start = self.telemetry.as_ref().map(|_| std::time::Instant::now());
        let previous = self.await_slot();
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.gpu_wait_ns = elapsed_ns(wait_start);
        }
        previous?;
        if let (Some(timing), Some(telemetry)) = (&mut self.timing, &mut self.telemetry) {
            timing.read(telemetry);
        }
        let encode_start = self.telemetry.as_ref().map(|_| std::time::Instant::now());
        let scene = self.instances.len() as u32;
        let layers = self.gather_layers();
        let recent = self.peak.note(self.instances.len());
        let slot = &mut self.instance_slots[self.instance_slot];
        let capacity = instance_capacity(self.instances.len(), slot.capacity, recent)?;
        let buffer_bytes = (capacity * std::mem::size_of::<Instance>()) as u64;
        if buffer_bytes > self.device.limits().max_buffer_size {
            return Err(RenderError::Capacity(
                "instance buffer exceeds device size limit",
            ));
        }
        if capacity != slot.capacity || slot.buffer.is_none() {
            slot.buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("frame quads"),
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
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.quad_count += self.instances.len() as u64;
            telemetry.vertex_bytes +=
                (self.instances.len() * std::mem::size_of::<Instance>()) as u64;
        }
        let mut encoder = self.device.create_command_encoder(&Default::default());
        if !self.shifts.is_empty() {
            let mut timing = self.timing.take();
            GpuTiming::copies(&mut timing, &mut encoder, Pass::Moves, |encoder| {
                self.encode_shifts(encoder);
            });
            self.timing = timing;
        }
        let buffer = self.instance_slots[self.instance_slot]
            .buffer
            .as_ref()
            .ok_or_else(|| {
                RenderError::Device("instance buffer missing after allocation".into())
            })?;
        if !self.instances.is_empty() {
            self.queue
                .write_buffer(buffer, 0, bytemuck::cast_slice(&self.instances));
        }
        // The frame's quads are in the GPU's buffer: keep only what recent frames needed.
        let keep = instance_capacity(self.instances.len(), self.instances.capacity(), recent)?;
        if keep < self.instances.capacity() {
            self.instances.shrink_to(keep);
        }
        if let Some(pipeline) = &self.pictures.pipeline {
            let _made = self
                .pictures
                .maps
                .upload(&self.device, &self.queue, &pipeline.map_layout);
            #[cfg(test)]
            {
                self.picture_objects += u64::from(_made);
            }
        }
        let view = self.retained.create_view(&Default::default());
        for (range, target) in segment_ranges(&self.segments, scene) {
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
                timestamp_writes: self
                    .timing
                    .as_mut()
                    .and_then(|timing| timing.pass(Pass::Cells)),
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind, &[]);
            pass.set_vertex_buffer(0, buffer.slice(..));
            pass.draw(0..6, range);
            drop(pass);
            if let Some(pipeline) = self.pictures.pipeline.as_ref() {
                generate_mips(
                    &mut encoder,
                    &pipeline.mip_pipeline,
                    (&texture.levels, &texture.mips),
                    self.timing.as_mut(),
                );
            }
        }
        for image in &self.images.entries {
            if !image.needs_levels() {
                continue;
            }
            if let Some(pipeline) = &self.pictures.pipeline {
                generate_mips(
                    &mut encoder,
                    &pipeline.image_mip_pipeline,
                    (&image.levels, &image.mips),
                    self.timing.as_mut(),
                );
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
                timestamp_writes: self
                    .timing
                    .as_mut()
                    .and_then(|timing| timing.pass(Pass::Scene)),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind, &[]);
            pass.set_vertex_buffer(0, buffer.slice(..));
            if self.segments.is_empty() {
                pass.draw(0..6, 0..scene);
            } else {
                // Atlas and picture runs in order; picture textures were rendered above.
                let mut current = Target::Scene;
                for (range, target) in segment_ranges(&self.segments, scene) {
                    match target {
                        Target::Offscreen(_) => continue,
                        Target::Scene if current != Target::Scene => {
                            pass.set_pipeline(&self.pipeline);
                            pass.set_bind_group(0, &self.bind, &[]);
                        }
                        Target::Picture(draw) => {
                            if !self.pictures.set(&mut pass, draw) {
                                continue;
                            }
                        }
                        Target::Scene => {}
                    }
                    current = target;
                    pass.draw(0..6, range);
                }
            }
        }
        if self.shaders.is_some() {
            if let Some(buffer) = self.instance_slots[self.instance_slot].buffer.clone() {
                self.encode_layers(&mut encoder, &buffer, &layers);
            }
            self.encode_shaders(&mut encoder);
        }
        if let Some((frame, _)) = &output {
            let bind = self.shown().1.clone();
            self.output.draw(
                &self.queue,
                &mut encoder,
                &frame.texture.create_view(&Default::default()),
                &bind,
                self.overlay.as_ref(),
                self.timing
                    .as_mut()
                    .and_then(|timing| timing.pass(Pass::Composite)),
            );
        }
        if let Some(timing) = &mut self.timing {
            timing.finish(&mut encoder);
        }
        let submission = self.queue.submit([encoder.finish()]);
        if let Some(timing) = &mut self.timing {
            timing.submitted(&submission);
        }
        if let Some(shaders) = &mut self.shaders {
            shaders.graph.submitted(&submission);
            shaders.moved = false;
        }
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.gpu_encode_submit_ns = elapsed_ns(encode_start);
        }
        let slot = &mut self.instance_slots[self.instance_slot];
        slot.submission = Some(submission);
        slot.held.append(&mut self.layer_sources);
        for image in &mut self.images.entries {
            image.stale &= !image.needs_levels();
            image.shrunk = false;
        }
        self.instance_slot = (self.instance_slot + 1) % FRAMES_IN_FLIGHT;
        // wgpu validates on the CPU as commands are recorded and submitted, so the scopes'
        // results are ready now: no GPU wait stands between this frame and its present.
        let validation_start = self.telemetry.as_ref().map(|_| std::time::Instant::now());
        let settled = match errors.take() {
            Some(errors) => self.settle(errors),
            None => self.check_failure(),
        };
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.gpu_validation_ns = elapsed_ns(validation_start);
        }
        settled?;
        let present_start = self.telemetry.as_ref().map(|_| std::time::Instant::now());
        let suboptimal = output.as_ref().is_some_and(|(_, suboptimal)| *suboptimal);
        // Without a window too, so that tests see which frames it is told of.
        if let Some(notify) = &self.before_present {
            notify();
        }
        if let Some((frame, _)) = output {
            self.queue.present(frame);
        }
        // Run completion callbacks (device loss among them) without blocking; the frame after
        // next waits for this one's work before reusing its instance buffer (see `await_slot`).
        let _ = self.device.poll(wgpu::PollType::Poll);
        #[cfg(test)]
        {
            self.presented += 1;
        }
        self.retained_valid = true;
        self.output.shown = self.output.scale;
        self.overlay_moved = false;
        self.pictures.textures.commit();
        self.prepare_pictures();
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.present_call_ns = elapsed_ns(present_start);
        }
        if suboptimal {
            self.configure_surface();
        }
        Ok(())
    }
}
/// The most quad runs (scene, picture and offscreen) one frame draws.
const MAX_SEGMENTS: usize = 4096;

/// Each segment's range of quads up to `end` (the scene's last), with its target.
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

fn mip_pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    layout: &wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let mip_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("native picture mips"),
        source: wgpu::ShaderSource::Wgsl(MIP_SHADER.into()),
    });
    let mip_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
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
        cache,
    })
}

fn picture_pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    format: wgpu::TextureFormat,
) -> PicturePipeline {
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
        ],
    });
    let map_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("picture maps"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: std::num::NonZeroU64::new(PictureMaps::SIZE as u64),
            },
            count: None,
        }],
    });
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("native pictures"),
        source: wgpu::ShaderSource::Wgsl(PICTURE_SHADER.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(&layout), Some(&map_layout)],
        immediate_size: 0,
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("native pictures"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[Some(Instance::LAYOUT)],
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
        cache,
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
    let mip_pipeline = mip_pipeline(device, cache, &mip_layout, format);
    let image_mip_pipeline = if format == IMAGE_FORMAT {
        mip_pipeline.clone()
    } else {
        self::mip_pipeline(device, cache, &mip_layout, IMAGE_FORMAT)
    };
    PicturePipeline {
        image_mip_pipeline,
        layout,
        map_layout,
        pipeline,
        sampler,
        mip_layout,
        mip_pipeline,
    }
}

/// Fill mip levels `1..` of a picture texture, each from the level before it.
fn generate_mips(
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &wgpu::RenderPipeline,
    (levels, binds): (&[wgpu::TextureView], &[wgpu::BindGroup]),
    timing: Option<&mut GpuTiming>,
) {
    let writes = timing.map(|timing| timing.passes(Pass::Mips, binds.len()));
    for (position, (bind, level)) in binds.iter().zip(levels.iter().skip(1)).enumerate() {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("native picture mip"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: level,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            timestamp_writes: writes.as_ref().and_then(|writes| writes(position)),
            ..Default::default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bind, &[]);
        pass.draw(0..3, 0..1);
    }
}

/// A view of each mip level of `texture`.
fn level_views(texture: &wgpu::Texture) -> Vec<wgpu::TextureView> {
    (0..texture.mip_level_count())
        .map(|level| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("mip level"),
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            })
        })
        .collect()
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
/// the picture's edges are antialiased over what lies under it. One that ends on cell borders
/// covers whole pixels, as the cells it replaces do.
const PICTURE_SHADER: &str = r#"
struct Out { @builtin(position) position: vec4<f32>, @location(0) @interpolate(flat) color: vec4<f32> };
@vertex fn vs(@builtin(vertex_index) index: u32, @location(0) rect: vec4<f32>, @location(2) color: vec4<f32>) -> Out {
    let far = vec2<bool>(index == 2u || index == 3u || index == 5u, index == 1u || index == 4u || index == 5u);
    var o: Out;
    o.position = vec4<f32>(select(rect.xy, rect.zw, far), 0.0, 1.0);
    o.color = color;
    return o;
}
struct PictureMap { c0: vec4<f32>, c1: vec4<f32>, c2: vec4<f32> };
@group(0) @binding(0) var picture: texture_2d<f32>;
@group(0) @binding(1) var picture_sampler: sampler;
@group(1) @binding(0) var<uniform> map: PictureMap;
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
    let smooth_edge = clamp(min(inside.x, inside.y) + 0.5, 0.0, 1.0);
    let coverage = select(smooth_edge, 1.0, map.c2.w > 0.0);
    if (q.z <= 0.0 || coverage <= 0.0) { discard; }
    return texel * i.color * coverage;
}
"#;

/// A texture for an image of `size`, with levels to show it smaller than it is if `mips`.
pub(crate) fn new_image_texture(
    device: &wgpu::Device,
    size: [u32; 2],
    mips: bool,
) -> wgpu::Texture {
    let mut usage = wgpu::TextureUsages::TEXTURE_BINDING
        | wgpu::TextureUsages::COPY_DST
        | wgpu::TextureUsages::COPY_SRC;
    if mips {
        usage |= wgpu::TextureUsages::RENDER_ATTACHMENT;
    }
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("image"),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: if mips {
            crate::native::mip_levels(size)
        } else {
            1
        },
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: IMAGE_FORMAT,
        usage,
        view_formats: &[],
    })
}

/// What draws the image `payload` from `texture`, made by [`new_image_texture`].
fn image_entry(
    device: &wgpu::Device,
    pipeline: &PicturePipeline,
    payload: &ImagePayload,
    texture: wgpu::Texture,
    frame: u64,
) -> ImageTexture {
    let levels = if has_mips(&texture) {
        level_views(&texture)
    } else {
        Vec::new()
    };
    ImageTexture {
        payload: payload.clone(),
        size: [texture.width(), texture.height()],
        bind: pipeline.bind(device, &texture.create_view(&Default::default())),
        mips: pipeline.mip_binds(device, &levels),
        levels,
        texture,
        stale: true,
        shrunk: false,
        used: frame,
        on_screen: true,
        shown: std::time::Instant::now(),
    }
}

/// One quad per instance, filled with its colour, or with an atlas bitmap in it: coverage
/// tinted by the colour, or colours multiplied by it. Texels are loaded, not sampled: a glyph's
/// are its pixels, and a scaled image shows the nearest.
const SHADER: &str = r#"
struct Out {
    @builtin(position) position: vec4<f32>,
    @location(0) texel: vec2<f32>,
    @location(1) @interpolate(flat) color: vec4<f32>,
    @location(2) @interpolate(flat) paint: u32,
};
@vertex fn vs(
    @builtin(vertex_index) index: u32,
    @location(0) rect: vec4<f32>,
    @location(1) texels: vec4<f32>,
    @location(2) color: vec4<f32>,
    @location(3) paint: u32,
) -> Out {
    let far = vec2<bool>(index == 2u || index == 3u || index == 5u, index == 1u || index == 4u || index == 5u);
    var o: Out;
    o.position = vec4<f32>(select(rect.xy, rect.zw, far), 0.0, 1.0);
    o.texel = select(texels.xy, texels.zw, far);
    o.color = color;
    o.paint = paint;
    return o;
}
@group(0) @binding(0) var masks: texture_2d_array<f32>;
@group(0) @binding(1) var colours: texture_2d_array<f32>;
@fragment fn fs(i: Out) -> @location(0) vec4<f32> {
    let texel = vec2<i32>(floor(i.texel));
    let layer = i32(i.paint >> 8u);
    switch i.paint & 0xffu {
        case 1u: { return vec4<f32>(i.color.rgb, i.color.a * textureLoad(masks, texel, layer, 0).r); }
        case 2u: { return i.color * textureLoad(colours, texel, layer, 0); }
        default: { return i.color; }
    }
}
"#;

/// The retained composition on the surface: a triangle covering it.
const OUTPUT_SHADER: &str = r#"
@vertex fn vs(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let at = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(at.x * 2.0 - 1.0, 1.0 - at.y * 2.0, 0.0, 1.0);
}
struct OutputMap { background: vec4<f32>, step: f32 };
@group(0) @binding(0) var composition: texture_2d<f32>;
@group(0) @binding(1) var composition_sampler: sampler;
@group(0) @binding(2) var<uniform> map: OutputMap;
@fragment fn fs(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    if (map.step == 1.0) { return textureLoad(composition, vec2<i32>(position.xy), 0); }
    let size = vec2<f32>(textureDimensions(composition, 0));
    let at = position.xy * map.step;
    if (any(at >= size)) { return map.background; }
    return textureSampleLevel(composition, composition_sampler, at / size, 0.0);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn instance_buffers_grow_in_powers_and_shrink_to_recent_need() {
        assert_eq!(instance_capacity(1, 0, 0).unwrap(), 64);
        assert_eq!(instance_capacity(65, 64, 65).unwrap(), 128);
        assert_eq!(instance_capacity(100, 128, 100).unwrap(), 128);
        assert_eq!(
            instance_capacity(MAX_INSTANCES, 64, 0).unwrap(),
            MAX_INSTANCES
        );
        assert!(instance_capacity(MAX_INSTANCES + 1, 64, 0).is_err());
        // A large buffer is kept while recent frames needed a quarter of it, then follows them.
        let large = 1 << 18;
        assert_eq!(instance_capacity(10, large, large / 4).unwrap(), large);
        assert_eq!(instance_capacity(10, large, 20_000).unwrap(), 32_768);
        // Small buffers are never worth remaking.
        assert_eq!(instance_capacity(1, 16_384, 1).unwrap(), 16_384);
        let mut peak = RecentPeak::default();
        assert_eq!(peak.note(large), large);
        for _ in 1..2 * RecentPeak::WINDOW {
            assert_eq!(peak.note(5), large);
        }
        assert_eq!(peak.note(5), 5);
    }

    #[test]
    fn instances_are_small() {
        assert_eq!(std::mem::size_of::<Instance>(), 44);
        assert_eq!([0.0, 0.5, 1.0, 2.0].map(unorm16), [0, 32768, 65535, 65535]);
    }

    /// Every shader parses and validate (uniformity included) exactly as the device would.
    /// Bands that move and what stays cover every pixel once, however they lie.
    #[test]
    fn still_areas_and_moved_ones_cover_the_image_once() {
        let shift = |x, width, from, to, height| Shift {
            x,
            width,
            from,
            to,
            height,
        };
        let (width, height) = (20, 16);
        for shifts in [
            vec![],
            vec![shift(0, 20, 3, 0, 13)],
            vec![shift(0, 20, 0, 0, 16)],
            // Side by side, overlapping in rows only, and one below them.
            vec![
                shift(0, 7, 2, 1, 9),
                shift(7, 5, 0, 4, 8),
                shift(15, 5, 9, 1, 3),
                shift(2, 18, 14, 13, 2),
            ],
        ] {
            let mut covered = vec![0; (width * height) as usize];
            let still = still_areas(&shifts, width, height);
            assert!(still.iter().all(|area| area.from == area.to));
            for area in shifts.iter().chain(&still) {
                for y in area.to..area.to + area.height {
                    for x in area.x..area.x + area.width {
                        covered[(y * width + x) as usize] += 1;
                    }
                }
            }
            assert!(covered.iter().all(|times| *times == 1), "{shifts:?}");
        }
    }

    #[test]
    fn shaders_validate() {
        use wgpu::naga::{
            front::wgsl,
            valid::{Capabilities, ValidationFlags, Validator},
        };
        for source in [SHADER, PICTURE_SHADER, MIP_SHADER, OUTPUT_SHADER] {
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
    /// draws nothing behind the horizon or outside the picture.
    #[test]
    fn picture_pipeline_draws_through_the_homography() {
        use crate::native::{apply_uv_map, uv_map};
        let context = device::own(&device::environment_request())
            .unwrap_or_else(|error| crate::renderer::native_render_tests::no_adapter(&error));
        let (device, queue) = (context.device(), context.queue());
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
        let pipeline = picture_pipeline(device, None, format);
        // The second map of two, so that its offset counts.
        let mut maps = PictureMaps {
            maps: vec![[[0.0; 4]; 3], map],
            ..PictureMaps::default()
        };
        assert!(maps.upload(device, queue, &pipeline.map_layout));
        assert!(!maps.upload(device, queue, &pipeline.map_layout));
        let bind = pipeline.bind(device, &picture.create_view(&Default::default()));
        let (_, map_bind) = maps.buffer.as_ref().unwrap();
        // One quad over the whole frame: the shader decides where the picture shows.
        let quad = Instance {
            rect: [-1.0, 1.0, 1.0, -1.0],
            texels: [0.0; 4],
            color: [u16::MAX; 4],
            paint: SOLID,
        };
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: std::mem::size_of::<Instance>() as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&buffer, 0, bytemuck::bytes_of(&quad));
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
            pass.set_bind_group(1, map_bind, &[maps.stride as u32]);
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
