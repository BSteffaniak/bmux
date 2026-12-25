//! Drawing a scene into textures.

use std::ops::Range;
use std::time::Duration;

use bmux_gpu::GpuContext;
use bmux_gpu::wgpu;
use bmux_gpu::wgpu::util::DeviceExt as _;
use bmux_tui_components::raster3d::{Effect, RasterStats, RenderError, SceneList};

use crate::assets::Assets;
use crate::pipelines::Pipelines;
use crate::prepare::{Prepared, Step, Sun};
use crate::projection::Projection;
use crate::resolve::{Resolve, has_finish, scene_needs_pass};
use crate::targets::{Colors, Layers, SceneTargets, Wanted};
use crate::timings::{END, START, Timings};
use crate::twins::{self, Twins};
use crate::words::{Words, word};

/// What was drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Drawn {
    /// What the CPU counts too. Triangles of meshes are culled on the GPU, so only quads' count
    /// as culled, and no pixels are counted.
    pub stats: RasterStats,
    /// How many draw calls it took.
    pub draw_calls: u32,
    /// How many passes went over the frame after the draws: at most one per colour wanted.
    pub passes: u32,
}

/// Draws scenes on one context.
///
/// Meshes and textures stay on the GPU between frames, so an unchanged one costs nothing to
/// draw again. Everything here belongs to the context: make another for another one.
#[derive(Debug)]
pub struct GpuRaster3d {
    context: GpuContext,
    pipelines: Pipelines,
    assets: Assets,
    pub(crate) twins: Twins,
    timings: Option<Timings>,
    prepared: Prepared,
    resolve: Resolve,
    words: Words,
}

/// Parts of a frame's buffer.
struct Parts {
    view: Range<u64>,
    instances: Range<u64>,
    quads: Range<u64>,
    shapes: Range<u64>,
}

/// A pass over the frame: from which colours to which, and the parts it reads.
struct Pass {
    from: Colors,
    to: Colors,
    lit: bool,
    settings: Range<u64>,
    lights: Range<u64>,
    tables: Range<u64>,
    /// What its effects read, if it has some.
    effects: Option<Range<u64>>,
}

fn unsupported(why: impl Into<String>) -> RenderError {
    RenderError::Unsupported(why.into())
}

impl GpuRaster3d {
    /// A renderer on `context`. This compiles the shaders, which may take a while.
    ///
    /// # Errors
    ///
    /// [`RenderError::Unsupported`] when the device cannot run them, as old OpenGL drivers
    /// cannot.
    pub fn new(context: &GpuContext) -> Result<Self, RenderError> {
        let device = context.device();
        let invalid = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipelines = Pipelines::new(device);
        if let Some(error) = switchy_async::owned::block_on(invalid.pop()) {
            return Err(unsupported(one_line(&error)));
        }
        Ok(Self {
            context: context.clone(),
            assets: Assets::new(device, context.queue(), pipelines.texture_layout.clone()),
            pipelines,
            twins: Twins::new(device),
            timings: Timings::new(context),
            prepared: Prepared::default(),
            resolve: Resolve::default(),
            words: Words::default(),
        })
    }

    /// The context it draws on.
    #[must_use]
    pub const fn context(&self) -> &GpuContext {
        &self.context
    }

    /// Whether everything `scene` needs is compiled and checked. Otherwise its first frame takes
    /// long: draw that where nobody waits for it.
    #[must_use]
    pub fn is_ready_for(&self, scene: &SceneList) -> bool {
        twins::is_known(self, scene)
    }

    /// Keep at most `bytes` of meshes and textures between frames (256 MiB unless told).
    /// Whatever a frame draws is kept for that frame.
    pub const fn set_asset_budget(&mut self, bytes: u64) {
        self.assets.budget = bytes;
    }

    /// Bytes of meshes and textures on the GPU.
    #[must_use]
    pub const fn asset_bytes(&self) -> u64 {
        self.assets.bytes()
    }

    /// Record drawing `scene` into `targets`, making them fit, with the colours `wanted` beside
    /// depths and tags.
    ///
    /// Nothing is read back or submitted: record what uses the targets after it, submit, and
    /// tell [`Self::submitted`]. Several scenes may be recorded in one encoder, into targets of
    /// their own.
    ///
    /// # Errors
    ///
    /// [`RenderError::Unsupported`] when this device cannot draw the scene at this size, with
    /// nothing recorded.
    pub fn render_into(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        scene: &SceneList,
        targets: &mut SceneTargets,
        wanted: Wanted,
    ) -> Result<Drawn, RenderError> {
        if targets.context() != self.context.id() {
            return Err(unsupported("targets of another GPU context"));
        }
        if wanted.shown {
            twins::admit(self, scene).map_err(unsupported)?;
        }
        let samples = targets.samples();
        self.assets.begin();
        let projection = scene
            .view()
            .map(|view| {
                self.prepared
                    .fill(scene, Projection::new(view), samples, &mut self.assets)
            })
            .transpose()
            .map_err(unsupported)?;
        if projection.is_none() {
            self.prepared = Prepared::default();
        }

        self.words.clear();
        let parts = Parts {
            view: self
                .words
                .part(&view_words(scene, projection.as_ref(), samples)),
            instances: self.words.part(&self.prepared.instances),
            quads: self.words.part(&self.prepared.quads),
            shapes: self.words.part(&self.prepared.shapes),
        };
        let (passes, shows) = self.plan(scene, projection.as_ref(), samples, wanted);
        let device = self.context.device();
        let bytes = self.words.bytes();
        let limits = device.limits();
        if bytes.len() as u64 > limits.max_buffer_size
            || passes.iter().any(|pass| {
                pass.lights.end - pass.lights.start > limits.max_storage_buffer_binding_size
            })
        {
            return Err(unsupported(format!("a scene of {} bytes", bytes.len())));
        }
        let layers = targets
            .fit(
                device,
                scene.pixels(),
                passes.iter().any(|pass| pass.to == Colors::Scene),
                passes.iter().any(|pass| pass.to == Colors::Shown),
            )
            .map_err(unsupported)?;
        let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("raster3d frame"),
            contents: bytes,
            usage: wgpu::BufferUsages::VERTEX
                | wgpu::BufferUsages::UNIFORM
                | wgpu::BufferUsages::STORAGE,
        });
        let headroom = projection
            .as_ref()
            .map_or(1.0, |projection| projection.headroom);
        let queries = self.timings.as_ref().map(Timings::queries);
        draw(
            encoder,
            &self.pipelines,
            layers,
            scene,
            &self.prepared.steps,
            (&buffer, &parts),
            headroom,
            queries.map(|queries| (queries, passes.is_empty())),
            device,
        );
        resolve(
            encoder,
            device,
            (&self.pipelines, &self.twins),
            layers,
            &buffer,
            (&passes, &scene.finish().effects),
            queries,
        );
        if let Some(timings) = &mut self.timings {
            timings.record(encoder);
        }
        [targets.scene_at, targets.shown_at] = shows;
        targets.depth_scale = projection
            .as_ref()
            .map(Projection::depth_scale)
            .unwrap_or_default();
        Ok(Drawn {
            stats: self.prepared.stats,
            draw_calls: count(self.prepared.steps.len()),
            passes: count(passes.len()),
        })
    }

    /// What was recorded since the last call has been submitted: needed only for
    /// [`Self::gpu_time`].
    pub fn submitted(&mut self, submission: &wgpu::SubmissionIndex) {
        if let Some(timings) = &mut self.timings {
            timings.submitted(submission);
        }
    }

    /// How long the GPU took for the newest frame it has told of, without readback; `None`
    /// until then, and always on a device without timestamps. Never waits.
    pub fn gpu_time(&mut self) -> Option<Duration> {
        self.timings.as_mut()?.latest()
    }

    /// The passes `wanted` takes, and where the scene and the finished picture will be.
    fn plan(
        &mut self,
        scene: &SceneList,
        projection: Option<&Projection<'_>>,
        samples: [u16; 2],
        wanted: Wanted,
    ) -> (Vec<Pass>, [Option<Colors>; 2]) {
        let lighting = scene_needs_pass(scene);
        let finishing = has_finish(scene.finish());
        let count = match scene.view() {
            Some(view) if lighting => self.resolve.light(view, scene.lights()),
            _ => 0,
        };
        let mut passes = Vec::new();
        let mut last = Colors::Drawn;
        let separate = wanted.scene || !finishing || scene.finish().reads_scene();
        if lighting && separate && (wanted.scene || wanted.shown) {
            passes.push(self.pass(
                scene,
                projection,
                samples,
                (last, Colors::Scene),
                count,
                false,
            ));
            last = Colors::Scene;
        }
        let scene_at = wanted.scene.then_some(last);
        if finishing && wanted.shown {
            // Lights and fog are in already where the scene was asked for too.
            let lights = if last == Colors::Drawn { count } else { 0 };
            passes.push(self.pass(
                scene,
                projection,
                samples,
                (last, Colors::Shown),
                lights,
                true,
            ));
            last = Colors::Shown;
        }
        (passes, [scene_at, wanted.shown.then_some(last)])
    }

    fn pass(
        &mut self,
        scene: &SceneList,
        projection: Option<&Projection<'_>>,
        samples: [u16; 2],
        (from, to): (Colors, Colors),
        lights: u32,
        finished: bool,
    ) -> Pass {
        let fogged = from == Colors::Scene;
        let effects = &scene.finish().effects;
        let effects = (finished && !effects.is_empty())
            .then(|| self.words.part(&twins::words(scene.view(), effects)));
        self.resolve
            .settle(scene, projection, samples, lights, finished, !fogged);
        Pass {
            from,
            to,
            lit: lights > 0,
            settings: self.words.part(&self.resolve.settings),
            lights: self.words.part(if lights > 0 {
                &self.resolve.lights
            } else {
                &[]
            }),
            tables: self.words.part(&self.resolve.tables),
            effects,
        }
    }
}

/// `error` without the lines that lead to its cause.
pub fn one_line(error: &wgpu::Error) -> String {
    let text = error.to_string();
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let cause: Vec<_> = lines
        .skip_while(|line| *line != "Caused by:")
        .skip(1)
        .collect();
    if cause.is_empty() {
        text
    } else {
        cause.join("; ")
    }
}

fn count(length: usize) -> u32 {
    u32::try_from(length).unwrap_or(u32::MAX)
}

const fn binding_of<'b>(buffer: &'b wgpu::Buffer, range: &Range<u64>) -> wgpu::BindingResource<'b> {
    wgpu::BindingResource::Buffer(wgpu::BufferBinding {
        buffer,
        offset: range.start,
        size: wgpu::BufferSize::new(range.end - range.start),
    })
}

/// The shaders' `View`.
fn view_words(
    scene: &SceneList,
    projection: Option<&Projection<'_>>,
    samples: [u16; 2],
) -> Vec<u32> {
    let sun = Sun::new(scene.environment());
    let (scale, near, toward) = projection.map_or(([0.0; 4], [0.0; 2], [0.0; 3]), |projection| {
        (
            projection.scale(),
            projection.near(),
            projection.turn(sun.toward),
        )
    });
    let pixels = scene.pixels();
    let [across, down] = samples.map(f64::from);
    [
        scale,
        [near[0], near[1], 0.0, 0.0],
        [toward[0], toward[1], toward[2], sun.ambient],
        [sun.color[0], sun.color[1], sun.color[2], 0.0],
        [
            f64::from(pixels.width) * across,
            f64::from(pixels.height) * down,
            across,
            down,
        ],
    ]
    .into_iter()
    .flatten()
    .map(word)
    .collect()
}

/// The passes after the draws.
fn resolve(
    encoder: &mut wgpu::CommandEncoder,
    device: &wgpu::Device,
    (pipelines, twins): (&Pipelines, &Twins),
    layers: &Layers,
    buffer: &wgpu::Buffer,
    (passes, effects): (&[Pass], &[Effect]),
    queries: Option<&wgpu::QuerySet>,
) {
    for (index, pass) in passes.iter().enumerate() {
        let colors = |at| match at {
            Colors::Drawn => Some(&layers.drawn),
            Colors::Scene => layers.scene.as_ref(),
            Colors::Shown => layers.shown.as_ref(),
        };
        let (Some(from), Some(to)) = (colors(pass.from), colors(pass.to)) else {
            continue;
        };
        let part = |binding, range: &Range<u64>| wgpu::BindGroupEntry {
            binding,
            resource: binding_of(buffer, range),
        };
        let view = |binding, view| wgpu::BindGroupEntry {
            binding,
            resource: wgpu::BindingResource::TextureView(view),
        };
        let mut entries = vec![
            part(0, &pass.settings),
            part(1, &pass.lights),
            part(2, &pass.tables),
            view(3, &from.view),
            view(4, &layers.depth.view),
            view(5, &to.view),
        ];
        let (pipeline, layout) = match &pass.effects {
            None => (
                &pipelines.resolve[usize::from(pass.lit)],
                &pipelines.resolve_layout,
            ),
            Some(words) => {
                entries.extend([part(6, words), view(7, &layers.tags.view)]);
                let Some(pipeline) = twins.pipeline(effects, pass.lit) else {
                    continue;
                };
                (pipeline, twins.layout())
            }
        };
        let bound = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("raster3d resolve"),
            layout,
            entries: &entries,
        });
        let last = index + 1 == passes.len();
        let mut compute = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("raster3d resolve"),
            timestamp_writes: queries.filter(|_| last).map(|query_set| {
                wgpu::ComputePassTimestampWrites {
                    query_set,
                    beginning_of_pass_write_index: None,
                    end_of_pass_write_index: Some(END),
                }
            }),
        });
        compute.set_pipeline(pipeline);
        compute.set_bind_group(0, &bound, &[]);
        compute.dispatch_workgroups(
            to.texture.width().div_ceil(16),
            to.texture.height().div_ceil(16),
            1,
        );
    }
}

/// The pass that draws the scene.
#[allow(clippy::too_many_arguments)] // Borrowed apart from the renderer, whose fields these are.
fn draw(
    encoder: &mut wgpu::CommandEncoder,
    pipelines: &Pipelines,
    layers: &Layers,
    scene: &SceneList,
    steps: &[Step],
    (buffer, parts): (&wgpu::Buffer, &Parts),
    headroom: f64,
    timing: Option<(&wgpu::QuerySet, bool)>,
    device: &wgpu::Device,
) {
    let sky = scene.environment().sky;
    let clear = |view, color| {
        Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(color),
                store: wgpu::StoreOp::Store,
            },
        })
    };
    let view = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("raster3d view"),
        layout: &pipelines.view_layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: binding_of(buffer, &parts.view),
        }],
    });
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("raster3d draws"),
        color_attachments: &[
            clear(
                &layers.drawn.view,
                wgpu::Color {
                    r: f64::from(sky.r) / 255.0,
                    g: f64::from(sky.g) / 255.0,
                    b: f64::from(sky.b) / 255.0,
                    a: 1.0,
                },
            ),
            clear(&layers.tags.view, wgpu::Color::TRANSPARENT),
        ],
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: &layers.depth.view,
            depth_ops: Some(wgpu::Operations {
                load: wgpu::LoadOp::Clear(0.0),
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        timestamp_writes: timing.map(|(query_set, only)| wgpu::RenderPassTimestampWrites {
            query_set,
            beginning_of_pass_write_index: Some(START),
            end_of_pass_write_index: only.then_some(END),
        }),
        occlusion_query_set: None,
        multiview_mask: None,
    });
    pass.set_bind_group(0, &view, &[]);
    replay(
        &mut pass,
        pipelines,
        &layers.drawn.texture,
        steps,
        (buffer, parts),
        headroom,
    );
}

/// The draw calls.
fn replay(
    pass: &mut wgpu::RenderPass<'_>,
    pipelines: &Pipelines,
    target: &wgpu::Texture,
    steps: &[Step],
    (buffer, parts): (&wgpu::Buffer, &Parts),
    headroom: f64,
) {
    #[allow(clippy::cast_precision_loss)] // At most 2^14.
    let size = [target.width() as f32, target.height() as f32];
    // Quads biased nearer than the near plane need depths above everyone else's.
    #[allow(clippy::cast_possible_truncation)] // Rounding to the GPU's precision is the point.
    let farthest = (1.0 / headroom) as f32;
    let deepen = |pass: &mut wgpu::RenderPass<'_>, most: f32| {
        if headroom > 1.0 {
            pass.set_viewport(0.0, 0.0, size[0], size[1], 0.0, most);
        }
    };
    for step in steps {
        match step {
            Step::Mesh {
                buffers,
                kind,
                first,
                count,
            } => {
                deepen(pass, farthest);
                pass.set_pipeline(pipelines.mesh(*kind));
                pass.set_vertex_buffer(0, buffers.buffer.slice(..buffers.indices_at));
                pass.set_vertex_buffer(1, buffer.slice(parts.instances.clone()));
                pass.set_index_buffer(
                    buffers.buffer.slice(buffers.indices_at..),
                    wgpu::IndexFormat::Uint32,
                );
                pass.draw_indexed(0..buffers.indices, 0, *first..first + count);
            }
            Step::Quads {
                texture,
                first,
                count,
                ..
            } => {
                deepen(pass, 1.0);
                pass.set_pipeline(&pipelines.quads);
                pass.set_bind_group(1, texture, &[]);
                pass.set_vertex_buffer(0, buffer.slice(parts.quads.clone()));
                pass.draw(*first..first + count, 0..1);
            }
            Step::Shapes { first, count } => {
                deepen(pass, 1.0);
                pass.set_pipeline(&pipelines.shapes);
                pass.set_vertex_buffer(0, buffer.slice(parts.shapes.clone()));
                pass.draw(0..6, *first..first + count);
            }
        }
    }
}
