//! A generic self-check: does this device draw and compute what it should?

use crate::{GpuContext, ReadbackRing};
use std::time::Duration;

const SIDE: u32 = 64;
const WORDS: u32 = 4096;

/// Draws a pattern of exact colours with one full-screen triangle.
const DRAW: &str = "
@vertex fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}
@fragment fn fragment(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
    let x = u32(at.x);
    let y = u32(at.y);
    let bytes = vec3<u32>((x * 7u + y * 13u) & 255u, (x ^ y) & 255u, (x * y) & 255u);
    return vec4<f32>(vec3<f32>(bytes) / 255.0, 1.0);
}
";

/// Mixes each word's index with integer arithmetic only, so there is one right answer.
const COMPUTE: &str = "
@group(0) @binding(0) var<storage, read_write> words: array<u32>;
@compute @workgroup_size(64) fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    var word = id.x * 2654435761u;
    for (var round = 0u; round < 16u; round++) {
        word = (word ^ (word >> 15u)) * 2246822519u + round;
    }
    words[id.x] = word;
}
";

fn expected_word(index: u32) -> u32 {
    (0..16).fold(index.wrapping_mul(2_654_435_761), |word, round| {
        (word ^ (word >> 15))
            .wrapping_mul(2_246_822_519)
            .wrapping_add(round)
    })
}

fn expected_pixel(x: u32, y: u32) -> [u8; 4] {
    let byte = |value: u32| (value & 255).to_le_bytes()[0];
    [byte(x * 7 + y * 13), byte(x ^ y), byte(x * y), 255]
}

/// Draws and computes a small known pattern and compares it with the CPU's.
///
/// Pixels must be within one step per channel, integers exact. Fit for [`crate::SharedGpu::self_check`], where a
/// renderer adds its own comparison.
///
/// # Errors
///
/// * What differed, or the error the device gave.
pub fn check_device(context: &GpuContext) -> Result<(), String> {
    let scope = context
        .device()
        .push_error_scope(wgpu::ErrorFilter::Validation);
    let result = check_draw(context).and_then(|()| {
        let compute = context
            .adapter()
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::COMPUTE_SHADERS);
        if compute
            && context
                .device()
                .limits()
                .max_compute_workgroups_per_dimension
                > 0
        {
            check_compute(context)
        } else {
            Ok(())
        }
    });
    let invalid = switchy_async::owned::block_on(scope.pop());
    invalid.map_or(result, |error| Err(error.to_string()))
}

fn read_back(
    context: &GpuContext,
    mut encoder: wgpu::CommandEncoder,
    copy: impl FnOnce(&mut ReadbackRing<1>, &mut wgpu::CommandEncoder) -> Option<crate::Ticket>,
) -> Result<Vec<u8>, String> {
    let mut ring = ReadbackRing::new(context, "self-check readback");
    let ticket = copy(&mut ring, &mut encoder).ok_or("no readback buffer")?;
    let submission = context.queue().submit([encoder.finish()]);
    ring.submitted(&ticket, submission);
    ring.wait(ticket, Duration::from_secs(10), |read| read.to_vec())
        .map_err(|error| error.to_string())
}

fn check_draw(context: &GpuContext) -> Result<(), String> {
    let device = context.device();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("self-check"),
        size: wgpu::Extent3d {
            width: SIDE,
            height: SIDE,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("self-check"),
        source: wgpu::ShaderSource::Wgsl(DRAW.into()),
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("self-check"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vertex"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fragment"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(format.into())],
        }),
        multiview_mask: None,
        cache: None,
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("self-check"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.draw(0..3, 0..1);
    }
    let pixels = read_back(context, encoder, |ring, encoder| {
        ring.copy_texture(encoder, &texture)
    })?;
    let expected = (0..SIDE).flat_map(|y| (0..SIDE).map(move |x| (x, y)));
    let (drawn, _) = pixels.as_chunks::<4>();
    if drawn.len() != (SIDE * SIDE) as usize {
        return Err(format!("{} pixels came back", drawn.len()));
    }
    for ((x, y), drawn) in expected.zip(drawn) {
        let expected = expected_pixel(x, y);
        if drawn
            .iter()
            .zip(expected)
            .any(|(drawn, expected)| drawn.abs_diff(expected) > 1)
        {
            return Err(format!(
                "pixel {x},{y} was drawn {drawn:?} instead of {expected:?}"
            ));
        }
    }
    Ok(())
}

fn check_compute(context: &GpuContext) -> Result<(), String> {
    let device = context.device();
    let size = u64::from(WORDS) * 4;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("self-check"),
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("self-check"),
        source: wgpu::ShaderSource::Wgsl(COMPUTE.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("self-check"),
        layout: None,
        module: &shader,
        entry_point: Some("main"),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    });
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("self-check"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: buffer.as_entire_binding(),
        }],
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups(WORDS / 64, 1, 1);
    }
    let bytes = read_back(context, encoder, |ring, encoder| {
        ring.copy_buffer(encoder, &buffer, 0, size)
    })?;
    let (words, _) = bytes.as_chunks::<4>();
    for (index, word) in (0..WORDS).zip(words) {
        let (word, expected) = (u32::from_ne_bytes(*word), expected_word(index));
        if word != expected {
            return Err(format!(
                "word {index} was computed as {word:#x} instead of {expected:#x}"
            ));
        }
    }
    Ok(())
}
