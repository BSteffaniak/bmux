//! Draws what a scene arranged: its sky, the sprites before it, and the light they give off.

use std::sync::Arc;

use bmux_gpu::{GpuContext, SharedTexture, wgpu};
use wgpu::util::DeviceExt as _;

use crate::ink::{Ink, Pixels};

const LIGHT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const SHOWN: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
/// How often the picture is halved for the light that spreads from it.
const SPREADS: usize = 6;
/// Pictures the window may still show while the next one is drawn.
const SHARED: usize = 3;
/// How many touches a frame knows of.
pub const TOUCHES: usize = 8;

/// What is furthest back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sky {
    LivingLight,
    DeepSpace,
    RetroGlass,
    NightCity,
}

impl Sky {
    const fn shader(self) -> &'static str {
        match self {
            Self::LivingLight => include_str!("../shaders/living_light.wgsl"),
            Self::DeepSpace => include_str!("../shaders/deep_space.wgsl"),
            Self::RetroGlass => include_str!("../shaders/retro_glass.wgsl"),
            Self::NightCity => include_str!("../shaders/night_city.wgsl"),
        }
    }
}

/// What every pass knows of the frame; `Frame` in `common.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Frame {
    pub size: [f32; 2],
    pub pointer: [f32; 2],
    pub light: [f32; 2],
    pub time: f32,
    pub dawn: f32,
    pub warmth: f32,
    pub dive: f32,
    pub perspective: f32,
    pub seed: f32,
    pub night: [f32; 4],
    pub low: [f32; 4],
    pub high: [f32; 4],
    pub warm: [f32; 4],
    /// Where the scene is seen from, in its own terms.
    pub view: [f32; 4],
    /// Where things rush to, and how fast.
    pub push: [f32; 2],
    /// How much the window is an old monitor, and how warm it is, from 0 to 1.
    pub tube: [f32; 2],
    pub touches: [[f32; 4]; TOUCHES],
}

/// What a sprite is drawn as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Card,
    Ink,
    Pill,
    Glow,
    Shade,
    /// `size` across; `more`: which one, how much goes on, whether it wakes, how far it turned.
    World,
    /// One that is being born.
    Newborn,
    /// A picture on an old monitor. `more`: how badly it is received, how much colour it has, and
    /// how strongly its edge glows.
    Channel,
    /// A picture upside down in a wet road.
    Mirror,
    /// Before everything, as large as the window.
    Rain,
}

/// Something that hangs in the scene, placed from its middle; `Sprite` in `sprites.wgsl`.
#[derive(Clone, Debug)]
pub struct Sprite {
    pub kind: Kind,
    /// Pixels right of, below and before the middle of the window.
    pub at: [f32; 3],
    pub size: [f32; 2],
    pub radius: f32,
    /// Around the upright axis, then around the level one.
    pub turn: [f32; 2],
    /// How far its light or shadow reaches.
    pub spread: f32,
    pub brightness: f32,
    pub opacity: f32,
    pub color: [f32; 4],
    pub more: [f32; 4],
    pub ink: Option<Ink>,
    /// How much of the ink's width and height is seen, from its top left corner.
    pub seen: f32,
}

impl Sprite {
    pub const fn new(kind: Kind, at: [f32; 3], size: [f32; 2]) -> Self {
        Self {
            kind,
            at,
            size,
            radius: 0.0,
            turn: [0.0; 2],
            spread: 0.0,
            brightness: 1.0,
            opacity: 1.0,
            color: [1.0; 4],
            more: [0.0; 4],
            ink: None,
            seen: 1.0,
        }
    }

    fn raw(&self) -> [f32; 24] {
        let kind = match self.kind {
            Kind::Card => 0.0,
            Kind::Ink => 1.0,
            Kind::Pill => 2.0,
            Kind::Glow => 3.0,
            Kind::Shade => 4.0,
            Kind::World => 5.0,
            Kind::Newborn => 6.0,
            Kind::Channel => 7.0,
            Kind::Mirror => 8.0,
            Kind::Rain => 9.0,
        };
        let ([x, y, z], [w, h], [yaw, pitch]) = (self.at, self.size, self.turn);
        let ([r, g, b, a], [m0, m1, m2, m3]) = (self.color, self.more);
        [
            x,
            y,
            z,
            self.opacity,
            w,
            h,
            self.radius,
            kind,
            yaw,
            pitch,
            self.spread,
            self.brightness,
            r,
            g,
            b,
            a,
            m0,
            m1,
            m2,
            m3,
            self.seen,
            0.0,
            0.0,
            0.0,
        ]
    }
}

struct Target {
    view: wgpu::TextureView,
    /// It and the sampler, to be read.
    read: wgpu::BindGroup,
    /// It alone, to be read beside another.
    beside: wgpu::BindGroup,
}

struct Targets {
    size: [u32; 2],
    sky: Target,
    scene: Target,
    spreads: Vec<Target>,
    shown: Vec<Arc<SharedTexture>>,
}

struct Pipelines {
    copy: wgpu::RenderPipeline,
    sprites: wgpu::RenderPipeline,
    bright: wgpu::RenderPipeline,
    shrink: wgpu::RenderPipeline,
    spread: wgpu::RenderPipeline,
    grade: wgpu::RenderPipeline,
}

/// Puts pixels on the GPU, on any thread.
#[derive(Clone)]
pub struct Inker {
    context: GpuContext,
    layout: wgpu::BindGroupLayout,
    smoothly: wgpu::Sampler,
}

impl Inker {
    /// Keep `pixels` on the GPU to draw with.
    pub fn ink(&self, pixels: &Pixels) -> Ink {
        Ink {
            size: pixels.size,
            bind: upload(&self.context, &self.layout, &self.smoothly, pixels),
        }
    }
}

/// Everything the scenes draw with on one GPU context.
pub struct Stage {
    context: GpuContext,
    pipelines: Pipelines,
    /// The skies seen so far.
    skies: Vec<(Sky, wgpu::RenderPipeline)>,
    frame: wgpu::Buffer,
    frame_bind: wgpu::BindGroup,
    inker: Inker,
    beside_layout: wgpu::BindGroupLayout,
    frame_layout: wgpu::BindGroupLayout,
    blank: wgpu::BindGroup,
    targets: Option<Targets>,
    generation: u64,
}

impl Stage {
    pub fn new(context: &GpuContext) -> Self {
        let device = context.device();
        let layout = |entries: &[wgpu::BindGroupLayoutEntry]| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: None,
                entries,
            })
        };
        let texture = wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let frame_layout = layout(&[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }]);
        let read_layout = layout(&[
            texture,
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ]);
        let beside_layout = layout(&[texture]);
        let smoothly = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            anisotropy_clamp: 8,
            ..wgpu::SamplerDescriptor::default()
        });
        let frame = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: size_of::<Frame>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let frame_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &frame_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: frame.as_entire_binding(),
            }],
        });
        let pipelines = Pipelines::new(device, &frame_layout, &read_layout, &beside_layout);
        let inker = Inker {
            context: context.clone(),
            layout: read_layout,
            smoothly,
        };
        let blank = inker.ink(&Pixels {
            size: [1, 1],
            rgba: vec![0; 4],
            colored: false,
        });
        Self {
            context: context.clone(),
            pipelines,
            skies: Vec::new(),
            frame,
            frame_bind,
            inker,
            beside_layout,
            frame_layout,
            blank: blank.bind,
            targets: None,
            generation: 0,
        }
    }

    pub const fn context(&self) -> &GpuContext {
        &self.context
    }

    fn sky(&self, sky: Sky) -> wgpu::RenderPipeline {
        let device = self.context.device();
        make(
            device,
            &module(device, sky.shader()),
            ["whole", "sky"],
            &[Some(&self.frame_layout)],
            LIGHT,
            None,
            &[],
            wgpu::PrimitiveTopology::TriangleList,
        )
    }

    pub const fn inker(&self) -> &Inker {
        &self.inker
    }

    fn target(&self, size: [u32; 2]) -> Target {
        let device = self.context.device();
        let view = device
            .create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: extent(size),
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: LIGHT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&wgpu::TextureViewDescriptor::default());
        Target {
            read: read(device, &self.inker.layout, &view, &self.inker.smoothly),
            beside: device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.beside_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                }],
            }),
            view,
        }
    }

    fn resize(&mut self, size: [u32; 2]) {
        if self.targets.as_ref().is_some_and(|kept| kept.size == size) {
            return;
        }
        let part = |by: u32| size.map(|side| side.div_ceil(by).max(1));
        self.targets = Some(Targets {
            size,
            // The sky has no fine lines: half as many pixels each way look the same.
            sky: self.target(part(2)),
            scene: self.target(size),
            spreads: (1..=SPREADS).map(|at| self.target(part(1 << at))).collect(),
            shown: Vec::new(),
        });
    }

    /// A picture nobody holds any more, or another one.
    fn free(&mut self, size: [u32; 2]) -> SharedTexture {
        let shown = &mut self.targets.as_mut().expect("sized before").shown;
        if let Some(at) = shown.iter().position(|kept| Arc::strong_count(kept) == 1)
            && let Ok(free) = Arc::try_unwrap(shown.swap_remove(at))
        {
            return free;
        }
        // One that stays held is its holder's.
        shown.truncate(SHARED - 1);
        let texture = self
            .context
            .device()
            .create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: extent(size),
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: SHOWN,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
        SharedTexture {
            view: texture.create_view(&wgpu::TextureViewDescriptor::default()),
            texture,
            generation: 0,
            context: self.context.id(),
        }
    }

    /// Draw `sprites`, the first of them furthest back, before the sky.
    pub fn draw(
        &mut self,
        sky: Sky,
        frame: &Frame,
        sprites: &[Sprite],
        size: [u32; 2],
    ) -> Arc<SharedTexture> {
        self.resize(size);
        if self.skies.iter().all(|(made, _)| *made != sky) {
            let made = self.sky(sky);
            self.skies.push((sky, made));
        }
        let mut shown = self.free(size);
        let device = self.context.device();
        let queue = self.context.queue();
        queue.write_buffer(&self.frame, 0, bytemuck::bytes_of(frame));
        let raw: Vec<[f32; 24]> = sprites.iter().map(Sprite::raw).collect();
        let instances = (!raw.is_empty()).then(|| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents: bytemuck::cast_slice(&raw),
                usage: wgpu::BufferUsages::VERTEX,
            })
        });
        let targets = self.targets.as_ref().expect("sized above");
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let mut fill = |to: &wgpu::TextureView,
                        pipeline: &wgpu::RenderPipeline,
                        binds: &[&wgpu::BindGroup],
                        over: bool| {
            let mut pass = pass(&mut encoder, to, over);
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &self.frame_bind, &[]);
            for (at, bind) in (1..).zip(binds) {
                pass.set_bind_group(at, *bind, &[]);
            }
            pass.draw(0..3, 0..1);
        };
        let made = self.skies.iter().find(|(made, _)| *made == sky);
        let (_, made) = made.expect("made above");
        fill(&targets.sky.view, made, &[], false);
        let scene = &targets.scene;
        fill(
            &scene.view,
            &self.pipelines.copy,
            &[&targets.sky.read],
            false,
        );
        if let Some(instances) = &instances {
            let mut pass = pass(&mut encoder, &scene.view, true);
            pass.set_pipeline(&self.pipelines.sprites);
            pass.set_bind_group(0, &self.frame_bind, &[]);
            pass.set_bind_group(2, &targets.sky.beside, &[]);
            pass.set_vertex_buffer(0, instances.slice(..));
            for (at, sprite) in (0..).zip(sprites) {
                let ink = sprite.ink.as_ref().map_or(&self.blank, |ink| &ink.bind);
                pass.set_bind_group(1, ink, &[]);
                pass.draw(0..4, at..at + 1);
            }
        }
        let mut fill = |to: &wgpu::TextureView,
                        pipeline: &wgpu::RenderPipeline,
                        binds: &[&wgpu::BindGroup],
                        over: bool| {
            let mut pass = pass(&mut encoder, to, over);
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &self.frame_bind, &[]);
            for (at, bind) in (1..).zip(binds) {
                pass.set_bind_group(at, *bind, &[]);
            }
            pass.draw(0..3, 0..1);
        };
        let spreads = &targets.spreads;
        fill(
            &spreads[0].view,
            &self.pipelines.bright,
            &[&scene.read],
            false,
        );
        for pair in spreads.windows(2) {
            fill(
                &pair[1].view,
                &self.pipelines.shrink,
                &[&pair[0].read],
                false,
            );
        }
        for pair in spreads.windows(2).rev() {
            fill(
                &pair[0].view,
                &self.pipelines.spread,
                &[&pair[1].read],
                true,
            );
        }
        let grade = &self.pipelines.grade;
        fill(
            &shown.view,
            grade,
            &[&scene.read, &spreads[0].beside],
            false,
        );
        queue.submit([encoder.finish()]);
        self.generation += 1;
        shown.generation = self.generation;
        let shown = Arc::new(shown);
        let targets = self.targets.as_mut().expect("sized above");
        targets.shown.push(Arc::clone(&shown));
        shown
    }
}

fn pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    to: &wgpu::TextureView,
    over: bool,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: to,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: if over {
                    wgpu::LoadOp::Load
                } else {
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                },
                store: wgpu::StoreOp::Store,
            },
        })],
        ..wgpu::RenderPassDescriptor::default()
    })
}

const fn extent([width, height]: [u32; 2]) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

fn read(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

/// A texture of `pixels` and of every smaller size of them, so that they stay calm when small.
fn upload(
    context: &GpuContext,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    pixels: &Pixels,
) -> wgpu::BindGroup {
    let mut levels = vec![(pixels.size, pixels.rgba.clone())];
    while let Some((size, rgba)) = levels.last()
        && size[0].max(size[1]) > 1
    {
        levels.push(halved(*size, rgba));
    }
    let device = context.device();
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: extent(pixels.size),
        mip_level_count: u32::try_from(levels.len()).unwrap_or(1),
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: if pixels.colored {
            wgpu::TextureFormat::Rgba8UnormSrgb
        } else {
            wgpu::TextureFormat::Rgba8Unorm
        },
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    // Through a buffer and a submission of its own: the queue's own way holds up frames that are
    // drawn meanwhile.
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    for (level, (size, rgba)) in (0..).zip(&levels) {
        let row = size[0] * 4;
        let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let mut rows = Vec::with_capacity(padded as usize * size[1] as usize);
        for line in rgba.chunks_exact(row as usize) {
            rows.extend_from_slice(line);
            rows.resize(rows.len() + (padded - row) as usize, 0);
        }
        let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: &rows,
            usage: wgpu::BufferUsages::COPY_SRC,
        });
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: None,
                },
            },
            wgpu::TexelCopyTextureInfo {
                mip_level: level,
                ..texture.as_image_copy()
            },
            extent(*size),
        );
    }
    context.queue().submit([encoder.finish()]);
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    read(device, layout, &view, sampler)
}

/// Each pixel the mean of four.
fn halved([width, height]: [u32; 2], rgba: &[u8]) -> ([u32; 2], Vec<u8>) {
    let half = [(width / 2).max(1), (height / 2).max(1)];
    let mut small = Vec::with_capacity(half[0] as usize * half[1] as usize * 4);
    let from = |x: u32, y: u32, part: usize| {
        let at = (y.min(height - 1) as usize * width as usize + x.min(width - 1) as usize) * 4;
        u32::from(rgba[at + part])
    };
    for y in 0..half[1] {
        for x in 0..half[0] {
            for part in 0..4 {
                let sum = from(2 * x, 2 * y, part)
                    + from(2 * x + 1, 2 * y, part)
                    + from(2 * x, 2 * y + 1, part)
                    + from(2 * x + 1, 2 * y + 1, part);
                small.push(u8::try_from((sum + 2) / 4).unwrap_or(u8::MAX));
            }
        }
    }
    (half, small)
}

impl Pipelines {
    fn new(
        device: &wgpu::Device,
        frame: &wgpu::BindGroupLayout,
        read: &wgpu::BindGroupLayout,
        beside: &wgpu::BindGroupLayout,
    ) -> Self {
        let module = |source| module(device, source);
        let make = |module: &wgpu::ShaderModule,
                    names: [&str; 2],
                    binds: usize,
                    format,
                    blend,
                    buffers: &[Option<wgpu::VertexBufferLayout<'_>>],
                    topology| {
            let layouts = [Some(frame), Some(read), Some(beside)];
            make(
                device,
                module,
                names,
                &layouts[..=binds],
                format,
                blend,
                buffers,
                topology,
            )
        };
        let sprites = module(include_str!("../shaders/sprites.wgsl"));
        let finish = module(include_str!("../shaders/finish.wgsl"));
        let added = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        };
        let list = wgpu::PrimitiveTopology::TriangleList;
        let whole =
            |fragment, blend| make(&finish, ["whole", fragment], 1, LIGHT, blend, &[], list);
        let attributes = wgpu::vertex_attr_array![
            0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Float32x4,
            5 => Float32x4
        ];
        Self {
            copy: whole("copy", None),
            bright: whole("bright", None),
            shrink: whole("shrink", None),
            spread: whole(
                "spread",
                Some(wgpu::BlendState {
                    color: added,
                    alpha: added,
                }),
            ),
            grade: make(&finish, ["whole", "grade"], 2, SHOWN, None, &[], list),
            sprites: make(
                &sprites,
                ["place", "draw"],
                2,
                LIGHT,
                Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                &[Some(wgpu::VertexBufferLayout {
                    array_stride: 96,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &attributes,
                })],
                wgpu::PrimitiveTopology::TriangleStrip,
            ),
        }
    }
}

/// `source` after what every shader begins with.
fn module(device: &wgpu::Device, source: &str) -> wgpu::ShaderModule {
    let source = [include_str!("../shaders/common.wgsl"), source].concat();
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

#[allow(clippy::too_many_arguments)] // all that differs between the pipelines
fn make(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    [vertex, fragment]: [&str; 2],
    binds: &[Option<&wgpu::BindGroupLayout>],
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
    buffers: &[Option<wgpu::VertexBufferLayout<'_>>],
    topology: wgpu::PrimitiveTopology,
) -> wgpu::RenderPipeline {
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: binds,
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some(vertex),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers,
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fragment),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology,
            ..wgpu::PrimitiveState::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}
