//! The shaders of a program's effects, each checked against its Rust function before it is used.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use bmux_gpu::{GpuContext, ReadbackRing, wgpu};
use bmux_tui::geometry::Size;
use bmux_tui::image::{ImagePayload, ImagePixelFormat};
use bmux_tui_components::raster3d::{
    CpuBackend, Effect, FrameBuffer, Recorder, RenderBackend, RenderSpec, SceneList, View,
};
use wgpu::{BufferBindingType, TextureSampleType};

use crate::compare::{alike, compare};
use crate::pipelines::{buffer, compute_bindings, compute_pipeline, module, texture, written};
use crate::renderer::{GpuRaster3d, one_line};
use crate::targets::{SceneTargets, Wanted};
use crate::words::word;

const RESOLVE: &str = include_str!("shaders/resolve.wgsl");
const EFFECTS: &str = include_str!("shaders/effects.wgsl");

/// Combinations of effects kept. A program has a few; one that makes its sources anew would
/// otherwise fill the memory with pipelines.
const MOST: usize = 16;

/// The view a twin is checked in: large enough that a wrong one shows.
const CHECKED: Size = Size::new(64, 24);

/// How long to wait for the checked picture.
const PATIENCE: Duration = Duration::from_secs(10);

/// The passes of the combinations of effects seen so far.
#[derive(Debug)]
pub struct Twins {
    layout: wgpu::BindGroupLayout,
    known: Vec<Known>,
}

#[derive(Debug)]
struct Known {
    sources: Vec<Arc<str>>,
    /// Without lights, and with; or why the GPU cannot draw them.
    pipelines: Result<[wgpu::ComputePipeline; 2], String>,
    checked: bool,
}

impl Known {
    fn is(&self, effects: &[Effect]) -> bool {
        let sources = effects
            .iter()
            .map(|effect| effect.twin().map(|twin| &twin.source));
        self.sources.iter().map(Some).eq(sources)
    }
}

impl Twins {
    pub fn new(device: &wgpu::Device) -> Self {
        let read = buffer(BufferBindingType::Storage { read_only: true });
        let layout = compute_bindings(
            device,
            "raster3d effects",
            &[
                (0, buffer(BufferBindingType::Uniform)),
                (1, read),
                (2, read),
                (3, texture(TextureSampleType::Float { filterable: false })),
                (4, texture(TextureSampleType::Depth)),
                (5, written()),
                (6, read),
                (7, texture(TextureSampleType::Uint)),
            ],
        );
        Self {
            layout,
            known: Vec::new(),
        }
    }

    pub const fn layout(&self) -> &wgpu::BindGroupLayout {
        &self.layout
    }

    /// The pass that ends in `effects`, with lights or without, once [`admit`] let them in.
    pub fn pipeline(&self, effects: &[Effect], lit: bool) -> Option<&wgpu::ComputePipeline> {
        let known = self.known.iter().find(|known| known.is(effects))?;
        let pipelines = known.pipelines.as_ref().ok()?;
        Some(&pipelines[usize::from(lit)])
    }

    /// Compile `effects`.
    fn compile(&self, context: &GpuContext, effects: &[Effect]) -> Known {
        let sources: Vec<_> = effects
            .iter()
            .filter_map(|effect| effect.twin().map(|twin| Arc::clone(&twin.source)))
            .collect();
        let device = context.device();
        let invalid = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let label = "raster3d effects";
        let shader = module(device, label, shader(&sources).into());
        let pipelines = [0.0, 1.0].map(|lit| {
            let constants = [("LIT", lit)];
            compute_pipeline(device, label, &shader, "resolve", &self.layout, &constants)
        });
        let error = switchy_async::owned::block_on(invalid.pop());
        Known {
            sources,
            pipelines: error.map_or(Ok(pipelines), |error| {
                Err(format!("an effect's shader: {}", one_line(&error)))
            }),
            checked: false,
        }
    }
}

/// `resolve.wgsl` with the effects of `sources` in it.
fn shader(sources: &[Arc<str>]) -> String {
    let (mut declared, mut called) = (EFFECTS.to_owned(), String::new());
    for (index, source) in sources.iter().enumerate() {
        let prefix = format!("effect{index}_");
        let offset = 4 + index;
        // Writing to a string cannot fail.
        let _ = write!(
            declared,
            "\nfn {prefix}data(index: u32) -> vec4<f32> {{\n    \
             return effect_words[bitcast<u32>(effect_words[{offset}].x) + index];\n}}\n{}\n",
            source.replace('$', &prefix)
        );
        let _ = write!(
            called,
            "color = rounded({prefix}shade(Pixel(id.xy, color, select(0.0, z, covered), \
             textureLoad(tags, id.xy, 0).r, effect_ray(at))));\n    "
        );
    }
    RESOLVE
        .replace("//@declarations", &declared)
        .replace("//@effects", &called)
}

/// What `effects.wgsl` binds as `effect_words`.
pub fn words(view: Option<&View>, effects: &[Effect]) -> Vec<u32> {
    let mut words = Vec::new();
    let zero = bmux_tui_components::world::Vec3::ZERO;
    let axes = view.map_or([zero; 4], |view| {
        let basis = &view.lens().basis;
        [view.camera().eye, basis.right, basis.up, basis.forward]
    });
    for axis in axes {
        words.extend([axis.x, axis.y, axis.z, 0.0].map(word));
    }
    let data = |effect: &Effect| effect.twin().map_or(0, |twin| twin.data.len());
    let mut at = 4 + effects.len();
    for effect in effects {
        words.extend([u32::try_from(at).unwrap_or(u32::MAX), 0, 0, 0]);
        at += data(effect);
    }
    for twin in effects.iter().filter_map(Effect::twin) {
        words.extend(twin.data.iter().flatten().map(|value| value.to_bits()));
    }
    words
}

/// Let `raster` draw `scene`'s effects, if it can and draws them as the CPU does.
///
/// # Errors
///
/// Why it cannot
pub fn admit(raster: &mut GpuRaster3d, scene: &SceneList) -> Result<(), String> {
    let effects = &scene.finish().effects;
    if effects.is_empty() {
        return Ok(());
    }
    let find = |raster: &GpuRaster3d| {
        let mut known = raster.twins.known.iter();
        known.position(|known| known.is(effects))
    };
    if find(raster).is_none() {
        if effects.iter().any(|effect| effect.twin().is_none()) {
            return Err("it has an effect without a GPU version".to_owned());
        }
        let known = raster.twins.compile(&raster.context().clone(), effects);
        if raster.twins.known.len() >= MOST {
            raster.twins.known.remove(0);
        }
        raster.twins.known.push(known);
    }
    let Some(at) = find(raster) else {
        return Err("effects without a pass".to_owned());
    };
    let known = &mut raster.twins.known[at];
    if let Err(why) = &known.pipelines {
        return Err(why.clone());
    }
    // Only what shows something says anything.
    if known.checked || scene.view().is_none() {
        return Ok(());
    }
    // From here on, so that the check itself may draw them.
    known.checked = true;
    let checked = check(raster, scene);
    if let Err(why) = &checked
        && let Some(at) = find(raster)
    {
        raster.twins.known[at].pipelines = Err(why.clone());
    }
    checked
}

/// Whether [`admit`] has nothing to do for `scene`: no shader to compile, nothing to check.
pub fn is_known(raster: &GpuRaster3d, scene: &SceneList) -> bool {
    let effects = &scene.finish().effects;
    let mut known = raster.twins.known.iter();
    effects.is_empty()
        || effects.iter().any(|effect| effect.twin().is_none())
        || known.any(|known| {
            known.is(effects)
                && (known.checked || known.pipelines.is_err() || scene.view().is_none())
        })
}

/// Compare a small picture of `scene` with the CPU's.
///
/// Only the effects are in question. Where surfaces lie in one plane the CPU and the GPU may well
/// show different ones: pixels that already differ without the effects say nothing of them.
fn check(raster: &mut GpuRaster3d, scene: &SceneList) -> Result<(), String> {
    let camera = scene.view().ok_or("no view")?.camera();
    let view = View::new(camera, CHECKED, 2.0).ok_or("no view")?;
    let mut recorder = Recorder::new();
    recorder.begin_again(scene, Some(&view), [1, 2]);
    let [expected, mut drawn] = both(raster, &recorder.finish(), &view)?;
    if compare(&expected, &drawn, |_, _| ())?.verdict().is_ok() {
        return Ok(());
    }
    recorder.clear_effects();
    let [bare, bare_drawn] = both(raster, &recorder.finish(), &view)?;
    let size = view.pixels();
    let (colors, ..) = drawn.buffers_mut(size);
    for ((y, x), color) in (0..size.height)
        .flat_map(|y| (0..size.width).map(move |x| (y, x)))
        .zip(colors)
    {
        if let (Some(a), Some(b), Some(shown)) = (
            bare.pixel(x, y),
            bare_drawn.pixel(x, y),
            expected.pixel(x, y),
        ) && !alike(a, b)
        {
            *color = u32::from_le_bytes([shown.r, shown.g, shown.b, u8::MAX]);
        }
    }
    compare(&expected, &drawn, |_, _| ())?
        .verdict()
        .map_err(|why| format!("an effect's shader is not its Rust function: {why}"))
}

/// `scene` as the CPU and as `raster` draw it.
fn both(
    raster: &mut GpuRaster3d,
    scene: &Arc<SceneList>,
    view: &View,
) -> Result<[FrameBuffer; 2], String> {
    let spec = RenderSpec::new().image(ImagePixelFormat::Rgba8);
    let expected = CpuBackend::new()
        .render(scene, &spec)
        .map_err(|error| error.to_string())?;
    let Some(ImagePayload::Pixels { bytes, .. }) = expected.image() else {
        return Err("no picture to compare with".to_owned());
    };
    let expected = pictured(view.pixels(), bytes);

    let context = raster.context().clone();
    let mut targets = SceneTargets::new(&context);
    let mut encoder = context
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("raster3d effects' check"),
        });
    let wanted = Wanted {
        scene: false,
        shown: true,
    };
    raster
        .render_into(&mut encoder, scene, &mut targets, wanted)
        .map_err(|error| error.to_string())?;
    let shown = targets.shown().ok_or("no picture")?;
    let mut ring = ReadbackRing::<1>::new(&context, "raster3d effects' check");
    let ticket = ring
        .copy_texture(&mut encoder, &shown.texture)
        .ok_or("no readback buffer")?;
    let submission = context.queue().submit([encoder.finish()]);
    raster.submitted(&submission);
    ring.submitted(&ticket, submission);
    let drawn = ring
        .wait(ticket, PATIENCE, |read| {
            pictured(view.pixels(), &read.to_vec())
        })
        .map_err(|error| error.to_string())?;
    Ok([expected, drawn])
}

fn pictured(size: Size, bytes: &[u8]) -> FrameBuffer {
    let mut frame = FrameBuffer::new();
    let (colors, ..) = frame.buffers_mut(size);
    for (color, pixel) in colors.iter_mut().zip(bytes.as_chunks().0) {
        *color = u32::from_le_bytes(*pixel);
    }
    frame
}
