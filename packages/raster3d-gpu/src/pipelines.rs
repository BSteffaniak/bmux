//! The pipelines, made once per context.

use std::borrow::Cow;

use bmux_gpu::wgpu;
use wgpu::{
    BindGroupLayoutEntry, BindingType, BufferBindingType, ShaderStages, TextureFormat,
    VertexFormat, VertexStepMode,
};

use crate::assets::VERTEX_WORDS;
use crate::prepare::{INSTANCE_WORDS, MeshKind, QUAD_WORDS, SHAPE_WORDS};

const COMMON: &str = include_str!("shaders/common.wgsl");

#[derive(Debug)]
pub struct Pipelines {
    pub view_layout: wgpu::BindGroupLayout,
    pub texture_layout: wgpu::BindGroupLayout,
    pub resolve_layout: wgpu::BindGroupLayout,
    /// By [`mesh_index`].
    meshes: [wgpu::RenderPipeline; 5],
    pub quads: wgpu::RenderPipeline,
    pub shapes: wgpu::RenderPipeline,
    /// Without lights, and with.
    pub resolve: [wgpu::ComputePipeline; 2],
}

const fn mesh_index(kind: MeshKind) -> usize {
    match kind {
        MeshKind::OneSided { mirrored, dithered } => mirrored as usize + 2 * dithered as usize,
        MeshKind::TwoSided => 4,
    }
}

const fn entry(binding: u32, visibility: ShaderStages, ty: BindingType) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility,
        ty,
        count: None,
    }
}

pub const fn buffer(ty: BufferBindingType) -> BindingType {
    BindingType::Buffer {
        ty,
        has_dynamic_offset: false,
        min_binding_size: None,
    }
}

pub const fn texture(sample_type: wgpu::TextureSampleType) -> BindingType {
    BindingType::Texture {
        sample_type,
        view_dimension: wgpu::TextureViewDimension::D2,
        multisampled: false,
    }
}

/// Attributes of consecutive 32-bit words from shader location `first`.
fn attributes(first: u32, formats: &[VertexFormat]) -> Vec<wgpu::VertexAttribute> {
    let mut offset = 0;
    formats
        .iter()
        .zip(first..)
        .map(|(format, shader_location)| {
            let attribute = wgpu::VertexAttribute {
                format: *format,
                offset,
                shader_location,
            };
            offset += format.size();
            attribute
        })
        .collect()
}

#[allow(clippy::unnecessary_wraps)] // Pipelines take optional layouts.
const fn layout(
    words: usize,
    step_mode: VertexStepMode,
    attributes: &[wgpu::VertexAttribute],
) -> Option<wgpu::VertexBufferLayout<'_>> {
    Some(wgpu::VertexBufferLayout {
        array_stride: words as u64 * 4,
        step_mode,
        attributes,
    })
}

/// What tells one drawing pipeline from another.
struct Drawing<'a> {
    label: &'a str,
    module: &'a wgpu::ShaderModule,
    entries: [&'a str; 2],
    layout: &'a wgpu::PipelineLayout,
    buffers: &'a [Option<wgpu::VertexBufferLayout<'a>>],
    /// The winding whose triangles are left out.
    culled: Option<wgpu::Face>,
}

fn drawing(device: &wgpu::Device, drawing: &Drawing<'_>) -> wgpu::RenderPipeline {
    let target = |format| {
        Some(wgpu::ColorTargetState {
            format,
            blend: None,
            write_mask: wgpu::ColorWrites::ALL,
        })
    };
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(drawing.label),
        layout: Some(drawing.layout),
        vertex: wgpu::VertexState {
            module: drawing.module,
            entry_point: Some(drawing.entries[0]),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: drawing.buffers,
        },
        primitive: wgpu::PrimitiveState {
            cull_mode: drawing.culled,
            ..wgpu::PrimitiveState::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: TextureFormat::Depth32Float,
            depth_write_enabled: Some(true),
            // The first of two draws at one depth stays, as on the CPU.
            depth_compare: Some(wgpu::CompareFunction::Greater),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: drawing.module,
            entry_point: Some(drawing.entries[1]),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[
                target(TextureFormat::Rgba8Unorm),
                target(TextureFormat::R32Uint),
            ],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn bindings(
    device: &wgpu::Device,
    label: &str,
    entries: &[BindGroupLayoutEntry],
) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries,
    })
}

fn layouts(
    device: &wgpu::Device,
    label: &str,
    layouts: &[Option<&wgpu::BindGroupLayout>],
) -> wgpu::PipelineLayout {
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: layouts,
        immediate_size: 0,
    })
}

pub fn module(device: &wgpu::Device, label: &str, source: Cow<'static, str>) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source),
    })
}

/// What a compute shader binds, by number.
pub fn compute_bindings(
    device: &wgpu::Device,
    label: &str,
    entries: &[(u32, BindingType)],
) -> wgpu::BindGroupLayout {
    let entries: Vec<_> = entries
        .iter()
        .map(|&(binding, ty)| entry(binding, ShaderStages::COMPUTE, ty))
        .collect();
    bindings(device, label, &entries)
}

/// A texture of colours a compute shader writes.
pub const fn written() -> BindingType {
    BindingType::StorageTexture {
        access: wgpu::StorageTextureAccess::WriteOnly,
        format: TextureFormat::Rgba8Unorm,
        view_dimension: wgpu::TextureViewDimension::D2,
    }
}

pub fn compute_pipeline(
    device: &wgpu::Device,
    label: &str,
    module: &wgpu::ShaderModule,
    entry: &str,
    layout: &wgpu::BindGroupLayout,
    constants: &[(&str, f64)],
) -> wgpu::ComputePipeline {
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: Some(&layouts(device, label, &[Some(layout)])),
        module,
        entry_point: Some(entry),
        compilation_options: wgpu::PipelineCompilationOptions {
            constants,
            ..wgpu::PipelineCompilationOptions::default()
        },
        cache: None,
    })
}

/// What `resolve.wgsl` binds, and its pipelines: without lights, and with.
fn resolving(device: &wgpu::Device) -> (wgpu::BindGroupLayout, [wgpu::ComputePipeline; 2]) {
    let label = "raster3d resolve";
    let read = buffer(BufferBindingType::Storage { read_only: true });
    let resolve_layout = compute_bindings(
        device,
        label,
        &[
            (0, buffer(BufferBindingType::Uniform)),
            (1, read),
            (2, read),
            (
                3,
                texture(wgpu::TextureSampleType::Float { filterable: false }),
            ),
            (4, texture(wgpu::TextureSampleType::Depth)),
            (5, written()),
        ],
    );
    let shader = module(device, label, include_str!("shaders/resolve.wgsl").into());
    let pipelines = [0.0, 1.0].map(|lit| {
        compute_pipeline(
            device,
            label,
            &shader,
            "resolve",
            &resolve_layout,
            &[("LIT", lit)],
        )
    });
    (resolve_layout, pipelines)
}

/// The mesh pipelines, by [`mesh_index`].
fn meshes(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    plain: &wgpu::PipelineLayout,
) -> [wgpu::RenderPipeline; 5] {
    let (x3, x4) = (VertexFormat::Float32x3, VertexFormat::Float32x4);
    let (scalar, color, whole) = (
        VertexFormat::Float32,
        VertexFormat::Unorm8x4,
        VertexFormat::Uint32,
    );
    let vertex = attributes(0, &[x3, x3, color]);
    let instance = attributes(
        3,
        &[x4, x4, x4, x3, x3, x3, color, scalar, scalar, whole, whole],
    );
    let mesh_buffers = [
        layout(VERTEX_WORDS, VertexStepMode::Vertex, &vertex),
        layout(INSTANCE_WORDS, VertexStepMode::Instance, &instance),
    ];
    // A front face is seen counter-clockwise, unless its instance is mirrored.
    let (back, front) = (Some(wgpu::Face::Back), Some(wgpu::Face::Front));
    [
        (["vertex", "solid"], back),
        (["vertex", "solid"], front),
        (["vertex", "dithered"], back),
        (["vertex", "dithered"], front),
        (["vertex_two_sided", "two_sided"], None),
    ]
    .map(|(entries, culled)| {
        drawing(
            device,
            &Drawing {
                label: "raster3d meshes",
                module,
                entries,
                layout: plain,
                buffers: &mesh_buffers,
                culled,
            },
        )
    })
}

impl Pipelines {
    pub fn new(device: &wgpu::Device) -> Self {
        let view_layout = bindings(
            device,
            "raster3d view",
            &[entry(
                0,
                ShaderStages::VERTEX_FRAGMENT,
                buffer(BufferBindingType::Uniform),
            )],
        );
        let unfiltered = wgpu::TextureSampleType::Float { filterable: false };
        let texture_layout = bindings(
            device,
            "raster3d texture",
            &[entry(0, ShaderStages::FRAGMENT, texture(unfiltered))],
        );
        let plain = layouts(device, "raster3d", &[Some(&view_layout)]);
        let textured = layouts(
            device,
            "raster3d textured",
            &[Some(&view_layout), Some(&texture_layout)],
        );

        let (resolve_layout, resolve) = resolving(device);
        let with_common =
            |label, source: &str| module(device, label, format!("{COMMON}\n{source}").into());
        let mesh = with_common("raster3d mesh", include_str!("shaders/mesh.wgsl"));
        let quad = with_common("raster3d quad", include_str!("shaders/quad.wgsl"));
        let point = with_common("raster3d point", include_str!("shaders/point.wgsl"));
        let (x2, x3, x4) = (
            VertexFormat::Float32x2,
            VertexFormat::Float32x3,
            VertexFormat::Float32x4,
        );
        let (scalar, color, whole) = (
            VertexFormat::Float32,
            VertexFormat::Unorm8x4,
            VertexFormat::Uint32,
        );
        let meshes = meshes(device, &mesh, &plain);
        let corner = attributes(0, &[x4, x2, x3, whole, whole]);
        let shape = attributes(0, &[x4, x4, x4, x4, x4, scalar, color, color, whole, whole]);
        Self {
            quads: drawing(
                device,
                &Drawing {
                    label: "raster3d quads",
                    module: &quad,
                    entries: ["vertex", "textured"],
                    layout: &textured,
                    buffers: &[layout(QUAD_WORDS, VertexStepMode::Vertex, &corner)],
                    culled: None,
                },
            ),
            shapes: drawing(
                device,
                &Drawing {
                    label: "raster3d sprites and streaks",
                    module: &point,
                    entries: ["vertex", "shaped"],
                    layout: &plain,
                    buffers: &[layout(SHAPE_WORDS, VertexStepMode::Instance, &shape)],
                    culled: None,
                },
            ),
            view_layout,
            texture_layout,
            resolve_layout,
            meshes,
            resolve,
        }
    }

    pub const fn mesh(&self, kind: MeshKind) -> &wgpu::RenderPipeline {
        &self.meshes[mesh_index(kind)]
    }
}
