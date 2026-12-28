//! A shader package on a device: its pipelines and the textures it brought along.

use std::num::NonZeroU64;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bmux_gpu::GpuContext;
use bmux_render_shaders::{
    AssetContent, BINDING_FIRST_INPUT, BINDING_FRAME, BINDING_PARAMETERS, BINDING_THEME,
    FrameUniforms, Manifest, Output, ParameterValues, ShaderPackage, TextureFormat, ThemeUniforms,
    UniformBlock as _, VERTEX_ENTRY, VERTEX_WGSL,
};

use crate::textures::Tex;

/// Fields of the frame's uniforms that the graph fills in for each pass. They follow from the
/// target's size and are no sign of change.
const OWN_FIELDS: [&str; 6] = [
    "resolution",
    "channel_resolution",
    "channel_time",
    "target_size",
    "target_origin",
    "window_size",
];

pub struct PassPipeline {
    pub pipeline: wgpu::RenderPipeline,
    pub layout: wgpu::BindGroupLayout,
    /// Inputs the shader declares; more than the manifest names in GLSL.
    pub inputs: usize,
}

/// A package ready to be drawn into targets of one format.
pub struct Program {
    /// Tells programs apart, also after one's memory was used again.
    pub(crate) id: u64,
    package: Arc<ShaderPackage>,
    pub(crate) passes: Vec<PassPipeline>,
    pub(crate) assets: Vec<Tex>,
    /// Where the uniforms it reads lie in the block.
    pub(crate) fields: Vec<Range<usize>>,
    pub(crate) reads_theme: bool,
}

/// The same program, not one built from the same source.
impl PartialEq for Program {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Program {}

impl std::fmt::Debug for Program {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Program")
            .field("id", &self.id)
            .field("name", &self.package.manifest.name)
            .finish_non_exhaustive()
    }
}

/// The format shaders see and draw a texture of `format` in: sRGB values as they are.
pub fn plain(format: wgpu::TextureFormat) -> wgpu::TextureFormat {
    format.remove_srgb_suffix()
}

pub const fn gpu_format(format: TextureFormat) -> wgpu::TextureFormat {
    match format {
        TextureFormat::Rgba8 => wgpu::TextureFormat::Rgba8Unorm,
        TextureFormat::Rgba16f => wgpu::TextureFormat::Rgba16Float,
    }
}

impl Program {
    /// Builds everything `package` needs to draw over pictures of `format`. The driver compiles
    /// here, which can take long: not on a thread that draws.
    ///
    /// # Errors
    ///
    /// * What the device refused.
    pub fn build(
        context: &GpuContext,
        package: &Arc<ShaderPackage>,
        format: wgpu::TextureFormat,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let device = context.device();
        let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let built = Self::pipelines(device, package, format, cache).and_then(|passes| {
            let assets = package
                .manifest
                .assets
                .iter()
                .map(|asset| {
                    asset_texture(context, &asset.content)
                        .map_err(|error| format!("{}: {error}", asset.name))
                })
                .collect::<Result<_, _>>()?;
            Ok((passes, assets))
        });
        for scope in [validation, internal, memory] {
            if let Some(error) = switchy_async::owned::block_on(scope.pop()) {
                return Err(error.to_string());
            }
        }
        let (passes, assets) = built?;
        if context.is_lost() {
            return Err(format!(
                "the GPU was lost: {}",
                context.lost_reason().unwrap_or_default()
            ));
        }
        let read = |name: &str| {
            package
                .passes
                .iter()
                .any(|pass| pass.facts.frame.contains(name))
        };
        Ok(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            fields: FrameUniforms::FIELDS
                .iter()
                .filter(|field| !OWN_FIELDS.contains(&field.wgsl) && read(field.wgsl))
                .map(|field| field.offset..field.offset + field.size)
                .collect(),
            reads_theme: package.passes.iter().any(|pass| pass.facts.theme),
            package: Arc::clone(package),
            passes,
            assets,
        })
    }

    fn pipelines(
        device: &wgpu::Device,
        package: &ShaderPackage,
        format: wgpu::TextureFormat,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Result<Vec<PassPipeline>, String> {
        let vertex = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("shader triangle"),
            source: wgpu::ShaderSource::Wgsl(VERTEX_WGSL.into()),
        });
        let manifest = &package.manifest;
        let parameters = ParameterValues::defaults(&manifest.parameters)
            .to_bytes(&manifest.parameters)
            .len();
        manifest
            .passes
            .iter()
            .zip(&package.passes)
            .map(|(pass, compiled)| {
                let format = match pass.output {
                    Output::Target => plain(format),
                    Output::Texture => gpu_format(pass.format),
                    Output::Feedback(index) => gpu_format(
                        manifest
                            .feedback
                            .get(index)
                            .ok_or("a pass writes a feedback buffer that is not there")?
                            .format,
                    ),
                };
                let layout = layout(device, compiled.bound_inputs, parameters);
                let fragment = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(&pass.name),
                    source: wgpu::ShaderSource::Wgsl(compiled.wgsl.as_str().into()),
                });
                let pipeline_layout =
                    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: None,
                        bind_group_layouts: &[Some(&layout)],
                        immediate_size: 0,
                    });
                let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(&pass.name),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &vertex,
                        entry_point: Some(VERTEX_ENTRY),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &fragment,
                        entry_point: Some(compiled.entry),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(format.into())],
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview_mask: None,
                    cache,
                });
                Ok(PassPipeline {
                    pipeline,
                    layout,
                    inputs: compiled.bound_inputs,
                })
            })
            .collect()
    }

    #[must_use]
    pub const fn package(&self) -> &Arc<ShaderPackage> {
        &self.package
    }

    pub(crate) fn manifest(&self) -> &Manifest {
        &self.package.manifest
    }

    /// The most pixels a changed pixel changes around it, with `active` passes; `None` when it
    /// can change any.
    pub(crate) fn reach(&self, active: &[bool]) -> Option<u32> {
        self.manifest()
            .passes
            .iter()
            .zip(active)
            .filter(|(_, active)| **active)
            .try_fold(0_u32, |sum, (pass, _)| {
                Some(sum.saturating_add(pass.reach?))
            })
    }

    /// The pass that writes feedback buffer `index`.
    pub(crate) fn writer(&self, index: usize) -> Option<usize> {
        self.manifest()
            .passes
            .iter()
            .position(|pass| pass.output == Output::Feedback(index))
    }

    /// Whether an active pass writes something for the next frame. Such a program draws all of
    /// its target or nothing, or parts of it would be older than others.
    pub(crate) fn remembers(&self, active: &[bool]) -> bool {
        self.manifest()
            .passes
            .iter()
            .zip(active)
            .any(|(pass, active)| *active && matches!(pass.output, Output::Feedback(_)))
    }
}

fn layout(device: &wgpu::Device, inputs: usize, parameters: usize) -> wgpu::BindGroupLayout {
    let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty,
        count: None,
    };
    let uniform = |binding, moves, size: usize| {
        entry(
            binding,
            wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: moves,
                min_binding_size: NonZeroU64::new(size as u64),
            },
        )
    };
    let mut entries = vec![
        uniform(BINDING_FRAME, true, FrameUniforms::SIZE),
        uniform(BINDING_THEME, false, ThemeUniforms::SIZE),
        uniform(BINDING_PARAMETERS, true, parameters),
    ];
    for binding in (BINDING_FIRST_INPUT..).step_by(2).take(inputs) {
        entries.push(entry(
            binding,
            wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
        ));
        entries.push(entry(
            binding + 1,
            wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        ));
    }
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("shader pass"),
        entries: &entries,
    })
}

/// Larger pictures than this are refused.
const MAX_ASSET_SIDE: u32 = 4096;

fn asset_texture(context: &GpuContext, asset: &AssetContent) -> Result<Tex, String> {
    let (size, pixels) = match asset {
        AssetContent::Noise { size, seed } => ([*size; 2], noise(*size, *seed)),
        AssetContent::File { bytes, .. } => {
            let image = bmux_raster::decode(bytes, MAX_ASSET_SIDE, MAX_ASSET_SIDE, 64 << 20)?;
            ([image.width, image.height], image.rgba)
        }
    };
    let texture = Tex::new(
        context.device(),
        "shader asset",
        size,
        wgpu::TextureFormat::Rgba8Unorm,
        1,
    );
    context.queue().write_texture(
        texture.texture.as_image_copy(),
        &pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(size[0] * 4),
            rows_per_image: None,
        },
        texture.texture.size(),
    );
    Ok(texture)
}

/// White noise: the four bytes of 32 random bits (PCG) for every texel.
fn noise(size: u32, seed: u32) -> Vec<u8> {
    let random = |value: u32| {
        let state = value.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
        let word = ((state >> ((state >> 28) + 4)) ^ state).wrapping_mul(277_803_737);
        (word >> 22) ^ word
    };
    (0..size * size)
        .flat_map(|texel| random(texel ^ random(seed)).to_le_bytes())
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn noise_is_even_and_differs_by_seed() {
        let noise = super::noise(64, 1);
        assert_eq!(noise.len(), 64 * 64 * 4);
        assert_ne!(noise, super::noise(64, 2));
        for channel in 0..4 {
            let sum: u64 = noise
                .iter()
                .skip(channel)
                .step_by(4)
                .map(|byte| u64::from(*byte))
                .sum();
            assert!((120..136).contains(&(sum / 4096)), "channel {channel}");
        }
    }
}
