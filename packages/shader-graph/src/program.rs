//! A shader package on a device: its pipelines and the textures it brought along.

use std::num::NonZeroU64;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bmux_gpu::GpuContext;
use bmux_render_shaders::{
    AssetContent, BINDING_FIRST_INPUT, BINDING_FRAME, BINDING_PARAMETERS, BINDING_THEME, Facts,
    FrameUniforms, InputSource, Manifest, Output, ParameterValues, Pass, ShaderPackage,
    TextureFormat, ThemeUniforms, UniformBlock as _, VERTEX_ENTRY, VERTEX_WGSL,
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
    /// Of what it draws.
    pub format: wgpu::TextureFormat,
    /// Where the uniforms it reads lie in the block.
    pub fields: Vec<Range<usize>>,
    pub theme: bool,
}

/// A package ready to be drawn into targets of one format.
pub struct Program {
    /// Tells programs apart, also after one's memory was used again.
    pub(crate) id: u64,
    package: Arc<ShaderPackage>,
    pub(crate) passes: Vec<PassPipeline>,
    pub(crate) assets: Vec<Tex>,
    cache: Option<wgpu::PipelineCache>,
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
        Ok(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            package: Arc::clone(package),
            passes,
            assets,
            cache: cache.cloned(),
        })
    }

    fn pipelines(
        device: &wgpu::Device,
        package: &ShaderPackage,
        format: wgpu::TextureFormat,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Result<Vec<PassPipeline>, String> {
        let manifest = &package.manifest;
        let parameters = ParameterValues::defaults(&manifest.parameters)
            .to_bytes(&manifest.parameters)
            .len();
        let stand_in = stand_in(manifest);
        manifest
            .passes
            .iter()
            .zip(&package.passes)
            .enumerate()
            .map(|(at, (pass, compiled))| {
                let format = match pass.output {
                    Output::Target => plain(format),
                    Output::Texture if stand_in == Some(at) => plain(format),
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
                let pipeline = pipeline(
                    device,
                    &pass.name,
                    (&compiled.wgsl, compiled.entry),
                    &layout,
                    format,
                    cache,
                );
                Ok(PassPipeline {
                    pipeline,
                    layout,
                    inputs: compiled.bound_inputs,
                    format,
                    fields: fields(pass, &compiled.facts),
                    theme: compiled.facts.theme,
                })
            })
            .collect()
    }

    /// The pipelines once more with `values` built in, as far as that can be done. They take the
    /// same bindings. The driver compiles here, which can take long.
    pub(crate) fn with_values(
        &self,
        context: &GpuContext,
        values: &ParameterValues,
        active: &[bool],
    ) -> Vec<Option<wgpu::RenderPipeline>> {
        let device = context.device();
        self.passes
            .iter()
            .zip(
                self.package
                    .manifest
                    .passes
                    .iter()
                    .zip(&self.package.passes),
            )
            .zip(active)
            .map(|((own, (pass, compiled)), active)| {
                let text = compiled.wgsl_with(values).filter(|_| *active)?;
                let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
                let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
                let built = pipeline(
                    device,
                    &pass.name,
                    (&text, compiled.entry),
                    &own.layout,
                    own.format,
                    self.cache.as_ref(),
                );
                let refused = [validation, internal]
                    .map(|scope| switchy_async::owned::block_on(scope.pop()).is_some());
                (!refused.contains(&true)).then_some(built)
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

    /// The pass that writes feedback buffer `index`.
    pub(crate) fn writer(&self, index: usize) -> Option<usize> {
        self.manifest()
            .passes
            .iter()
            .position(|pass| pass.output == Output::Feedback(index))
    }

    /// The pass that draws the target: the last one, or while that does not run its first input.
    pub(crate) fn last(&self, active: &[bool]) -> usize {
        let last = active.len().saturating_sub(1);
        match stand_in(self.manifest()) {
            Some(pass) if active.get(last) == Some(&false) => pass,
            _ => last,
        }
    }

    /// The format a pass that draws a texture was built for.
    pub(crate) fn texture_format(
        &self,
        pass: usize,
        target: wgpu::TextureFormat,
    ) -> wgpu::TextureFormat {
        if stand_in(self.manifest()) == Some(pass) {
            plain(target)
        } else {
            gpu_format(self.manifest().passes[pass].format)
        }
    }

    /// What `source` is for pass `reader`, and which pass reads it: one that does not run stands
    /// for its own first input. An asset that is not there is nothing at all.
    pub(crate) fn source(
        &self,
        active: &[bool],
        source: InputSource,
        reader: usize,
    ) -> (InputSource, usize) {
        let idle = match source {
            InputSource::Pass(pass) if !active[pass] => pass,
            InputSource::Feedback(index) => match self.writer(index) {
                Some(writer) if writer < reader && !active[writer] => writer,
                _ => return (source, reader),
            },
            _ => return (source, reader),
        };
        self.manifest().passes[idle]
            .inputs
            .first()
            .map_or((NOTHING, reader), |input| {
                self.source(active, input.source, idle)
            })
    }

    /// Which active passes can draw something else when only time goes by. One that settles
    /// does not count: it says itself when it draws.
    pub(crate) fn moving(&self, active: &[bool]) -> Vec<bool> {
        let passes = &self.manifest().passes;
        let mut moving = vec![false; passes.len()];
        for (at, pass) in passes.iter().enumerate() {
            let rests = pass.settles.is_some() || pass.every.is_some();
            let by_itself = match pass.output {
                Output::Feedback(_) => !rests,
                _ => self.package.passes[at].facts.moves(),
            };
            moving[at] = active[at]
                && (by_itself
                    || pass.inputs.iter().any(|input| {
                        match self.source(active, input.source, at) {
                            (InputSource::Pass(from), _) => moving[from],
                            (InputSource::Feedback(index), reader) => {
                                self.writer(index).is_some_and(|writer| {
                                    writer != at && (writer >= reader || moving[writer])
                                })
                            }
                            _ => false,
                        }
                    }));
        }
        moving
    }
}

fn pipeline(
    device: &wgpu::Device,
    name: &str,
    (text, entry): (&str, &str),
    layout: &wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
    cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
    let module = |label, text: &str| {
        device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(text.into()),
        })
    };
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(name),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: &module("shader triangle", VERTEX_WGSL),
            entry_point: Some(VERTEX_ENTRY),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &module(name, text),
            entry_point: Some(entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(format.into())],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache,
    })
}

/// An asset no program has.
pub const NOTHING: InputSource = InputSource::Asset(usize::MAX);

/// The pass that draws the target while the last one does not run.
fn stand_in(manifest: &Manifest) -> Option<usize> {
    let last = manifest.passes.last()?;
    match last.inputs.first()?.source {
        InputSource::Pass(pass) if !last.when.0.is_empty() => Some(pass),
        _ => None,
    }
}

/// The uniforms whose change is a reason to run `pass` again. Time is none for a pass that says
/// when it runs.
fn fields(pass: &Pass, facts: &Facts) -> Vec<Range<usize>> {
    let rests = pass.settles.is_some() || pass.every.is_some();
    FrameUniforms::FIELDS
        .iter()
        .filter(|field| {
            facts.frame.contains(field.wgsl)
                && !OWN_FIELDS.contains(&field.wgsl)
                && !(rests && Facts::MOVING.contains(&field.wgsl))
        })
        .map(|field| field.offset..field.offset + field.size)
        .collect()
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
