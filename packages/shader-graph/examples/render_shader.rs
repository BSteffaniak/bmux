//! Draws a shader over a PNG, for looking at it without a terminal:
//!
//! ```text
//! cargo run -p bmux_shader_graph --example render_shader -- \
//!     picture.png crt --preset amber --set curvature=0.2 --time 2 -o out.png
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_gpu::{ContextOptions, GpuContext, ReadbackRing};
use bmux_render_policy::AdapterRequest;
use bmux_render_shaders::{Catalog, FrameUniforms, Limits, RawValue, ShaderPackage, ThemeUniforms};
use bmux_shader_graph::{Chain, Effect, EffectKey, Frame, Graph, Program, Rect, Region, Target};

struct Arguments {
    picture: PathBuf,
    shader: String,
    preset: Option<String>,
    values: BTreeMap<String, RawValue>,
    /// Seconds drawn, at 30 frames each, before the picture is taken.
    time: f32,
    out: PathBuf,
}

fn arguments() -> Option<Arguments> {
    let mut words = std::env::args().skip(1);
    let mut found = Arguments {
        picture: words.next()?.into(),
        shader: words.next()?,
        preset: None,
        values: BTreeMap::new(),
        time: 1.0,
        out: "shader.png".into(),
    };
    while let Some(word) = words.next() {
        match word.as_str() {
            "--preset" => found.preset = Some(words.next()?),
            "--time" => found.time = words.next()?.parse().ok()?,
            "-o" => found.out = words.next()?.into(),
            "--set" => {
                let assignment = words.next()?;
                let (name, value) = assignment.split_once('=')?;
                found.values.insert(name.into(), RawValue::parse(value));
            }
            _ => return None,
        }
    }
    Some(found)
}

fn main() -> Result<(), String> {
    let arguments = arguments().ok_or(
        "usage: PICTURE.png SHADER [--preset NAME] [--set NAME=VALUE] [--time SECONDS] [-o OUT.png]",
    )?;
    let bytes = std::fs::read(&arguments.picture).map_err(|error| error.to_string())?;
    let picture = bmux_raster::decode(&bytes, 8192, 8192, 1 << 28).map_err(|e| e.to_string())?;
    let size = [picture.width, picture.height];

    let path = PathBuf::from(&arguments.shader);
    let package = if path.exists() {
        ShaderPackage::load(&path, &Limits::default())
    } else {
        Catalog::default().load(&arguments.shader)
    };
    let package = Arc::new(package.map_err(|error| error.to_string())?);
    let (values, problems) = package.values(arguments.preset.as_deref(), &arguments.values, false);
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }

    let context = GpuContext::create(&AdapterRequest::default(), &ContextOptions::default(), None)
        .map_err(|error| error.to_string())?
        .context;
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let started = Instant::now();
    let program = Arc::new(Program::build(&context, &package, format, None)?);
    let built = started.elapsed();
    let texture = context.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("picture"),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[wgpu::TextureFormat::Rgba8Unorm],
    });
    context.queue().write_texture(
        texture.as_image_copy(),
        &picture.rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(size[0] * 4),
            rows_per_image: None,
        },
        texture.size(),
    );

    let mut graph = Graph::new(&context);
    let area = Rect::of_size(size);
    let mut ring = ReadbackRing::<1>::new(&context, "picture");
    let mut uniforms = FrameUniforms {
        time_delta: 1.0 / 30.0,
        frame_rate: 30.0,
        animating: 1,
        ..FrameUniforms::default()
    };
    let mut drawn = None;
    while uniforms.time <= arguments.time {
        let mut encoder = context
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let shown = graph
            .encode(
                &mut encoder,
                &Frame {
                    composition: &texture,
                    layers: &[],
                    theme: &ThemeUniforms::default(),
                    chains: &[Chain {
                        target: Target {
                            pane: None,
                            area,
                            visible: vec![area],
                        },
                        effects: vec![Effect {
                            id: 0,
                            program: &program,
                            values: &values,
                            uniforms: &uniforms,
                            lighter: false,
                        }],
                    }],
                    damage: &Region::default(),
                },
            )
            .ok_or("nothing was drawn")?;
        graph.submitted(&context.queue().submit([encoder.finish()]));
        context
            .device()
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|error| error.to_string())?;
        drawn = Some(shown.texture);
        uniforms.time += uniforms.time_delta;
        uniforms.frame += 1;
    }

    let mut encoder = context
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let ticket = ring
        .copy_texture(&mut encoder, &drawn.ok_or("no frame was drawn")?)
        .ok_or("no buffer")?;
    ring.submitted(&ticket, context.queue().submit([encoder.finish()]));
    let pixels = ring
        .wait(ticket, Duration::from_secs(60), |read| read.to_vec())
        .map_err(|error| error.to_string())?;
    let png = bmux_raster::png::encode_rgba_png(size[0], size[1], &pixels)?;
    std::fs::write(&arguments.out, png).map_err(|error| error.to_string())?;

    let key = EffectKey {
        pane: None,
        effect: 0,
    };
    let cost = graph.cost(key).unwrap_or_default();
    println!(
        "{}: {}x{} on {}, built in {built:.0?}, {:.2} ms a frame ({:.2?}), {:.1} MiB",
        arguments.out.display(),
        size[0],
        size[1],
        context.info().name,
        cost.iter().sum::<f32>(),
        cost,
        graph.bytes() as f64 / f64::from(1 << 20),
    );
    Ok(())
}
