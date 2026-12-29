//! One frame of effects, from the picture to what the window shows.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_gpu::GpuContext;
use bmux_render_shaders::{
    Address, BINDING_FIRST_INPUT, BINDING_FRAME, BINDING_PARAMETERS, BINDING_THEME, Filter,
    FrameUniforms, Input, InputSource, Layer, Output, ParameterValues, ThemeUniforms,
    UniformBlock as _,
};

use crate::blit::Blit;
use crate::program::{gpu_format, plain};
use crate::textures::{Pool, Tex};
use crate::timing::{Costs, Timing};
use crate::{Budget, Program, Rect, Region};

/// The most inputs a pass can have, as `bmux_render_shaders::Limits` has it.
const MAX_INPUTS: usize = 8;
/// Frames that bind groups and memories nobody uses are kept for.
const KEPT_FRAMES: u64 = 8;

/// An effect of a target, from frame to frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EffectKey {
    /// The target's number; `None` for the window.
    pub pane: Option<u64>,
    pub effect: u64,
}

/// What a chain is drawn over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// `None` for the window: its chain comes last and covers everything.
    pub pane: Option<u64>,
    /// In pixels of the picture.
    pub area: Rect,
    /// The parts of `area` nothing else covers.
    pub visible: Vec<Rect>,
}

/// One shader over a target.
#[derive(Debug, Clone, Copy)]
pub struct Effect<'a> {
    /// Its number in the target: what the shader keeps from frame to frame follows it.
    pub id: u64,
    pub program: &'a Arc<Program>,
    pub values: &'a ParameterValues,
    /// Positions are relative to the target. The sizes of the pass, target and window are
    /// filled in.
    pub uniforms: &'a FrameUniforms,
}

/// The effects over one target, in the order they are drawn.
#[derive(Debug, Clone)]
pub struct Chain<'a> {
    pub target: Target,
    pub effects: Vec<Effect<'a>>,
}

/// A frame to draw.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    /// The picture. It must allow copies from it and views without sRGB conversion.
    pub composition: &'a wgpu::Texture,
    /// The parts of the picture that shaders asked for, as large as it. Missing ones are
    /// transparent.
    pub layers: &'a [(Layer, &'a wgpu::Texture)],
    pub theme: &'a ThemeUniforms,
    pub chains: &'a [Chain<'a>],
    /// What of the picture or its layers differs from the frame before.
    pub damage: &'a Region,
}

/// What the window shows instead of the picture.
#[derive(Debug, Clone)]
pub struct Shown {
    /// In the picture's size and format. It keeps its content until the next frame.
    pub texture: wgpu::Texture,
    /// Whether anything in it differs from the frame before.
    pub changed: bool,
}

/// What decides that everything has to be drawn again.
#[derive(PartialEq, Eq)]
struct Shape {
    target: Target,
    /// Numbers of the effects and their programs.
    effects: Vec<(u64, u64)>,
}

struct Memory {
    program: u64,
    uniforms: Vec<u8>,
    values: Vec<u8>,
    /// For each feedback buffer in use, two textures and which one the last frame wrote.
    feedback: Vec<Option<([Tex; 2], usize)>>,
    seen: u64,
}

#[derive(PartialEq, Eq, Hash)]
struct BindKey {
    program: u64,
    pass: usize,
    textures: [u64; MAX_INPUTS],
    /// Numbers of the uniform buffer and the theme's.
    buffer: u64,
}

struct Buffer {
    buffer: wgpu::Buffer,
    /// How many there were before it.
    number: u64,
}

/// What one effect of a chain has to do.
struct Work {
    active: Vec<bool>,
    values: Vec<u8>,
    /// What of the target it draws.
    run: Region,
}

/// Draws effects, and owns what that takes on one device.
pub struct Graph {
    context: GpuContext,
    pool: Pool,
    blit: Option<Blit>,
    samplers: HashMap<(Filter, Address), wgpu::Sampler>,
    transparent: Tex,
    theme: wgpu::Buffer,
    theme_values: Option<ThemeUniforms>,
    uniforms: Option<Buffer>,
    /// This frame's uniforms.
    bytes: Vec<u8>,
    binds: HashMap<BindKey, (wgpu::BindGroup, u64)>,
    memories: HashMap<EffectKey, Memory>,
    shapes: Vec<Shape>,
    /// The picture with the panes' effects.
    paned: Option<Tex>,
    /// What the window's chain draws.
    shaded: Option<Tex>,
    /// Textures of the caller, with when they were last used.
    outside: Vec<(Tex, u64)>,
    timing: Option<Timing>,
    costs: Costs,
    /// Size of the picture.
    window: [u32; 2],
    frame: u64,
}

impl std::fmt::Debug for Graph {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Graph")
            .field("frame", &self.frame)
            .field("bytes", &self.bytes())
            .finish_non_exhaustive()
    }
}

const fn everything(size: [u32; 2]) -> Rect {
    Rect::of_size(size)
}

impl Graph {
    /// Whether the device can read a picture's sRGB values as they are, which shaders need.
    /// OpenGL's older devices cannot.
    #[must_use]
    pub fn supported(context: &GpuContext) -> bool {
        context
            .adapter()
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::VIEW_FORMATS)
    }

    #[must_use]
    pub fn new(context: &GpuContext) -> Self {
        let device = context.device();
        Self {
            pool: Pool::default(),
            blit: None,
            samplers: HashMap::new(),
            transparent: Tex::new(
                device,
                "no input",
                [1, 1],
                wgpu::TextureFormat::Rgba8Unorm,
                1,
            ),
            theme: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("shader theme"),
                size: ThemeUniforms::SIZE as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            theme_values: None,
            uniforms: None,
            bytes: Vec::new(),
            binds: HashMap::new(),
            memories: HashMap::new(),
            shapes: Vec::new(),
            paned: None,
            shaded: None,
            outside: Vec::new(),
            timing: Timing::new(context),
            costs: Costs::default(),
            window: [1, 1],
            frame: 0,
            context: context.clone(),
        }
    }

    /// Records drawing `frame`. `None` when no chain has an effect, so that the picture is to
    /// be shown as it is. After submitting the encoder, call [`Self::submitted`].
    pub fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        frame: &Frame<'_>,
    ) -> Option<Shown> {
        self.frame += 1;
        if let Some(timing) = &mut self.timing {
            timing.begin(&mut self.costs);
        }
        let size = [frame.composition.width(), frame.composition.height()];
        let format = frame.composition.format();
        let picture = everything(size);
        self.window = size;
        let chains: Vec<&Chain<'_>> = frame
            .chains
            .iter()
            .filter(|chain| {
                !chain.effects.is_empty() && !chain.target.area.within(picture).is_empty()
            })
            .collect();
        let fits = |tex: &Tex| tex.size() == size && tex.texture.format() == format;
        self.paned = self.paned.take().filter(fits);
        self.shaded = self.shaded.take().filter(fits);
        let resized = self.paned.is_none() && self.shaded.is_none();
        let shapes: Vec<Shape> = chains.iter().map(|chain| shape(chain)).collect();
        let whole = resized || shapes != self.shapes;
        self.shapes = shapes;
        if chains.is_empty() {
            self.forget();
            self.paned = None;
            self.shaded = None;
            return None;
        }
        let mut damage = if whole {
            Region::from(picture)
        } else {
            frame.damage.of(picture)
        };
        let theme_changed = self.set_theme(frame.theme);
        self.reserve_uniforms(&chains);

        let composition = self.outside(frame.composition);
        let layers: Vec<(Layer, Tex)> = frame
            .layers
            .iter()
            .map(|(layer, texture)| (*layer, self.outside(texture)))
            .collect();
        let mut changed = false;
        let mut shown = composition;
        if chains.iter().any(|chain| chain.target.pane.is_some()) {
            let paned = self.paned.get_or_insert_with(|| {
                Tex::new(self.context.device(), "panes with shaders", size, format, 1)
            });
            let paned = paned.clone();
            changed |= !damage.is_empty();
            copy(encoder, &shown, [0, 0], &paned, [0, 0], damage.rects());
            for chain in chains.iter().filter(|chain| chain.target.pane.is_some()) {
                let drawn = self.pane(
                    encoder,
                    chain,
                    (&shown, &layers),
                    &paned,
                    &damage,
                    theme_changed,
                );
                for rect in drawn {
                    changed = true;
                    damage.add(rect);
                }
            }
            shown = paned;
        } else {
            self.paned = None;
        }
        if let Some(chain) = chains.iter().find(|chain| chain.target.pane.is_none()) {
            let device = self.context.device();
            let shaded = self
                .shaded
                .get_or_insert_with(|| Tex::new(device, "window with shaders", size, format, 1))
                .clone();
            if let Some(work) = self.plan(chain, &damage, size, theme_changed) {
                self.run(encoder, chain, &work, (&shown, &layers), size, &shaded);
                changed = true;
            }
            shown = shaded;
        } else {
            self.shaded = None;
        }
        if let Some(uniforms) = &self.uniforms {
            self.context
                .queue()
                .write_buffer(&uniforms.buffer, 0, &self.bytes);
        }
        if let Some(timing) = &mut self.timing {
            timing.finish(encoder);
        }
        self.forget();
        Some(Shown {
            texture: shown.texture,
            changed,
        })
    }

    /// Says that the encoder of the last [`Self::encode`] was submitted.
    pub fn submitted(&mut self, submission: &wgpu::SubmissionIndex) {
        if let Some(timing) = &mut self.timing {
            timing.submitted(submission);
        }
    }

    /// Draw everything anew next time: a frame was recorded but never submitted, or the caller
    /// lost track of what changed.
    pub fn invalidate(&mut self) {
        self.shapes.clear();
    }

    /// Forgets what shaders kept from earlier frames.
    pub fn clear_feedback(&mut self) {
        for memory in self.memories.values_mut() {
            memory.feedback.clear();
        }
        self.invalidate();
    }

    pub const fn set_budget(&mut self, budget: Option<Budget>) {
        self.costs.budget = budget;
    }

    /// Whether the GPU can time passes. Without that, no cost is known and no budget exceeded.
    #[must_use]
    pub const fn measures(&self) -> bool {
        self.timing.is_some()
    }

    /// Average milliseconds of each pass of an effect, once known.
    #[must_use]
    pub fn cost(&self, key: EffectKey) -> Option<&[f32]> {
        self.costs.of(key)
    }

    /// Waits for the times of the frames submitted so far. Returns the GPU milliseconds of all
    /// passes of the last one, 0 if it had none; `None` where the GPU cannot time passes. For
    /// measuring: a window has no time to wait.
    pub fn wait_for_times(&mut self, longest: Duration) -> Option<f32> {
        let timing = self.timing.as_mut()?;
        self.costs.last = 0.0;
        let started = Instant::now();
        while timing.waits() && started.elapsed() < longest {
            let _ = self.context.device().poll(wgpu::PollType::Poll);
            timing.collect(&mut self.costs);
        }
        Some(self.costs.last)
    }

    /// The effects that took longer than the budget for too many frames in a row.
    pub fn exceeded(&self) -> impl Iterator<Item = EffectKey> + '_ {
        self.costs.exceeded()
    }

    /// GPU memory of all textures.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        let kept = self
            .memories
            .values()
            .flat_map(|memory| memory.feedback.iter().flatten())
            .flat_map(|(textures, _)| textures);
        kept.chain(&self.paned)
            .chain(&self.shaded)
            .map(Tex::bytes)
            .sum::<u64>()
            + self.pool.bytes()
    }

    /// Drops textures not used for a while. Returns when the next is due.
    pub fn release_idle(&mut self, now: Instant) -> Option<Instant> {
        self.pool.release_idle(now)
    }

    /// Drops what no recent frame used.
    fn forget(&mut self) {
        let frame = self.frame;
        let recent = |seen: u64| seen + KEPT_FRAMES > frame;
        self.binds.retain(|_, (_, seen)| recent(*seen));
        self.outside.retain(|(_, seen)| recent(*seen));
        // An effect that is gone begins anew when it comes back.
        self.memories.retain(|_, memory| memory.seen == frame);
        let memories = &self.memories;
        self.costs.retain(|key| memories.contains_key(key));
    }

    /// Brings the theme to the GPU if it changed, and says whether it did.
    fn set_theme(&mut self, theme: &ThemeUniforms) -> bool {
        if self.theme_values.as_ref() == Some(theme) {
            return false;
        }
        self.context
            .queue()
            .write_buffer(&self.theme, 0, &theme.to_bytes());
        // Afterglow in the old colours would be wrong.
        if self.theme_values.replace(theme.clone()).is_some() {
            for memory in self.memories.values_mut() {
                memory.feedback.clear();
            }
        }
        true
    }

    fn align(&self, bytes: usize) -> usize {
        bytes.next_multiple_of(
            self.context
                .device()
                .limits()
                .min_uniform_buffer_offset_alignment as usize,
        )
    }

    /// Makes room for every uniform the frame can need, before anything binds the buffer.
    fn reserve_uniforms(&mut self, chains: &[&Chain<'_>]) {
        self.bytes.clear();
        let needed: usize = chains
            .iter()
            .flat_map(|chain| &chain.effects)
            .map(|effect| {
                let manifest = effect.program.manifest();
                // No type takes more than 16 bytes.
                self.align(manifest.parameters.len().max(1) * 16)
                    + self.align(FrameUniforms::SIZE) * manifest.passes.len()
            })
            .sum();
        let needed = needed as u64;
        if self
            .uniforms
            .as_ref()
            .is_none_or(|uniforms| uniforms.buffer.size() < needed)
        {
            self.uniforms = Some(Buffer {
                number: self.uniforms.as_ref().map_or(0, |old| old.number + 1),
                buffer: self
                    .context
                    .device()
                    .create_buffer(&wgpu::BufferDescriptor {
                        label: Some("shader uniforms"),
                        size: needed.next_power_of_two(),
                        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    }),
            });
        }
    }

    /// Adds uniforms to the frame's and returns their offset.
    fn add_uniforms(&mut self, write: impl FnOnce(&mut Vec<u8>)) -> u32 {
        let start = self.align(self.bytes.len());
        self.bytes.resize(start, 0);
        write(&mut self.bytes);
        u32::try_from(start).unwrap_or(u32::MAX)
    }

    fn outside(&mut self, texture: &wgpu::Texture) -> Tex {
        let frame = self.frame;
        if let Some((tex, seen)) = self
            .outside
            .iter_mut()
            .find(|(tex, _)| tex.texture == *texture)
        {
            *seen = frame;
            return tex.clone();
        }
        let tex = Tex::of(texture.clone());
        self.outside.push((tex.clone(), frame));
        tex
    }

    /// Draws a pane's chain into `paned`. Returns what it changed there.
    fn pane(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        chain: &Chain<'_>,
        (picture, layers): (&Tex, &[(Layer, Tex)]),
        paned: &Tex,
        damage: &Region,
        theme_changed: bool,
    ) -> Vec<Rect> {
        let area = chain.target.area.within(everything(picture.size()));
        let (origin, size) = ([area.x, area.y], area.size());
        let Some(work) = self.plan(chain, &damage.of(area), size, theme_changed) else {
            return Vec::new();
        };
        let format = plain(picture.texture.format());
        let device = self.context.device().clone();
        // The first effect reads everything it can depend on; its own region says how far.
        let read = chain.effects.first().zip(work.first()).map_or_else(
            || Region::from(everything(size)),
            |(effect, work)| needed(effect.program, work, size),
        );
        let part = |pool: &mut Pool, encoder: &mut wgpu::CommandEncoder, whole: &Tex| {
            let tex = pool.take(&device, size, format, 1);
            let moved: Vec<Rect> = read.rects().to_vec();
            copy(encoder, whole, origin, &tex, [0, 0], &moved);
            tex
        };
        let source = part(&mut self.pool, encoder, picture);
        let wanted: Vec<(Layer, Tex)> = layers
            .iter()
            .filter(|(layer, _)| {
                chain
                    .effects
                    .iter()
                    .any(|effect| effect.program.package().layers().contains(layer))
            })
            .map(|(layer, whole)| (*layer, part(&mut self.pool, encoder, whole)))
            .collect();
        let drawn = self.pool.take(&device, size, format, 1);
        self.run(encoder, chain, &work, (&source, &wanted), size, &drawn);
        let last = work.last().map_or_default(|work| work.run.clone());
        let shown: Vec<Rect> = chain
            .target
            .visible
            .iter()
            .map(|visible| visible.within(area).from(origin))
            .flat_map(|visible| last.rects().iter().map(move |rect| rect.within(visible)))
            .filter(|rect| !rect.is_empty())
            .collect();
        for rect in &shown {
            copy_rect(
                encoder,
                &drawn,
                [rect.x, rect.y],
                paned,
                [rect.x + origin[0], rect.y + origin[1]],
                rect.size(),
            );
        }
        for tex in wanted.iter().map(|(_, tex)| tex).chain([&source, &drawn]) {
            self.pool.give_back(tex);
        }
        shown
            .into_iter()
            .map(|rect| {
                Rect::new(
                    rect.x + origin[0],
                    rect.y + origin[1],
                    rect.width,
                    rect.height,
                )
            })
            .collect()
    }

    /// Works out what each effect of a chain has to draw, given what of the target changed.
    /// `None`: nothing.
    fn plan(
        &mut self,
        chain: &Chain<'_>,
        damage: &Region,
        size: [u32; 2],
        theme_changed: bool,
    ) -> Option<Vec<Work>> {
        let all = Region::from(everything(size));
        let mut dirty = damage.clone();
        let mut work: Vec<Work> = Vec::with_capacity(chain.effects.len());
        for effect in &chain.effects {
            let program = effect.program;
            let manifest = program.manifest();
            let values = effect.values.to_bytes(&manifest.parameters);
            let active: Vec<bool> = manifest
                .passes
                .iter()
                .map(|pass| pass.when.holds(effect.values))
                .collect();
            let key = EffectKey {
                pane: chain.target.pane,
                effect: effect.id,
            };
            let uniforms = effect.uniforms.to_bytes();
            let known = self.memories.get(&key).filter(|memory| {
                memory.program == program.id
                    && memory.values == values
                    && program
                        .fields
                        .iter()
                        .all(|field| memory.uniforms[field.clone()] == uniforms[field.clone()])
            });
            let remembers = program.remembers(&active);
            let changed = known.is_none()
                || (theme_changed && program.reads_theme)
                || (remembers && (effect.uniforms.animating != 0 || theme_changed));
            let memory = self.memories.entry(key).or_insert_with(|| Memory {
                program: program.id,
                uniforms: Vec::new(),
                values: Vec::new(),
                feedback: Vec::new(),
                seen: 0,
            });
            if memory.program != program.id {
                memory.program = program.id;
                memory.feedback.clear();
            }
            memory.uniforms = uniforms;
            memory.values.clone_from(&values);
            memory.seen = self.frame;
            dirty = match program.reach(&active) {
                _ if changed => all.clone(),
                _ if dirty.is_empty() => dirty,
                Some(reach) if !remembers => dirty.widened(reach, size),
                _ => all.clone(),
            };
            work.push(Work {
                active,
                values,
                run: Region::default(),
            });
        }
        if dirty.is_empty() {
            return None;
        }
        // Textures between effects keep nothing, so each draws what those after it read.
        let mut run = dirty;
        for (work, effect) in work.iter_mut().zip(&chain.effects).rev() {
            if effect.program.remembers(&work.active) {
                run = all.clone();
            }
            work.run = run;
            run = needed(effect.program, work, size);
        }
        Some(work)
    }

    /// Draws the effects of a chain, the last one into `to`.
    fn run(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        chain: &Chain<'_>,
        work: &[Work],
        (picture, layers): (&Tex, &[(Layer, Tex)]),
        size: [u32; 2],
        to: &Tex,
    ) {
        let device = self.context.device().clone();
        let format = plain(to.texture.format());
        let mut source = picture.clone();
        let mut lent: Option<Tex> = None;
        for (at, (effect, work)) in chain.effects.iter().zip(work).enumerate() {
            let last = at + 1 == chain.effects.len();
            let target = if last {
                to.clone()
            } else {
                self.pool.take(&device, size, format, 1)
            };
            self.effect(
                encoder,
                &chain.target,
                (effect, work),
                (&source, layers),
                size,
                &target,
            );
            if let Some(tex) = lent.take() {
                self.pool.give_back(&tex);
            }
            if !last {
                lent = Some(target.clone());
            }
            source = target;
        }
    }

    fn effect(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        place: &Target,
        (effect, work): (&Effect<'_>, &Work),
        (picture, layers): (&Tex, &[(Layer, Tex)]),
        size: [u32; 2],
        target: &Tex,
    ) {
        let program = effect.program;
        let manifest = program.manifest();
        let key = EffectKey {
            pane: place.pane,
            effect: effect.id,
        };
        let grid = effect.uniforms.grid_size;
        let values = self.add_uniforms(|bytes| bytes.extend_from_slice(&work.values));
        let feedback = self.feedback(key, program, &work.active, size, grid);
        let reading = Reading {
            program,
            active: &work.active,
            picture,
            layers,
            feedback: &feedback,
            transparent: self.transparent.clone(),
        };
        let mut drawn: Vec<Option<Tex>> = vec![None; manifest.passes.len()];
        let mut lent: Vec<Tex> = Vec::new();
        let mut smaller: Vec<(u64, Tex)> = Vec::new();
        let around = needed(program, work, size);
        for (at, pass) in manifest.passes.iter().enumerate() {
            if !work.active[at] {
                continue;
            }
            let output = match pass.output {
                Output::Target => target.clone(),
                Output::Feedback(index) => {
                    let Some(Some((textures, now))) = feedback.get(index) else {
                        continue;
                    };
                    textures[1 - *now].clone()
                }
                Output::Texture => {
                    let largest = self.context.device().limits().max_texture_dimension_2d;
                    let tex = self.pool.take(
                        self.context.device(),
                        pass.size.resolve(size, grid, largest),
                        gpu_format(pass.format),
                        1,
                    );
                    lent.push(tex.clone());
                    tex
                }
            };
            let mut textures: Vec<Tex> = pass
                .inputs
                .iter()
                .map(|input| {
                    let tex = reading.input(input.source, at, &drawn);
                    if input.mipmaps {
                        self.smaller(encoder, &mut smaller, &tex)
                    } else {
                        tex
                    }
                })
                .collect();
            textures.resize(program.passes[at].inputs, self.transparent.clone());
            let uniforms = pass_uniforms(
                effect.uniforms,
                place,
                self.window,
                size,
                &output,
                &textures,
            );
            let uniforms = self.add_uniforms(|bytes| bytes.extend(uniforms.to_bytes()));
            let bind = self.bind(program, at, &pass.inputs, &textures);
            let region = if pass.output == Output::Target {
                work.run.clone()
            } else {
                around.scaled(size, output.size())
            };
            let writes = self.timing.as_mut().and_then(|timing| timing.pass(key, at));
            draw(
                encoder,
                &program.passes[at].pipeline,
                (&bind, &[uniforms, values]),
                &output,
                &region,
                writes,
            );
            drawn[at] = Some(output);
        }
        for tex in lent.iter().chain(smaller.iter().map(|(_, tex)| tex)) {
            self.pool.give_back(tex);
        }
        if let Some(memory) = self.memories.get_mut(&key) {
            // What was written is what the next frame reads.
            for (_, now) in memory.feedback.iter_mut().flatten() {
                *now = 1 - *now;
            }
        }
    }

    /// The feedback buffers that active passes write, made or made anew where their size
    /// changed. The others are dropped, so that they begin empty.
    fn feedback(
        &mut self,
        key: EffectKey,
        program: &Program,
        active: &[bool],
        size: [u32; 2],
        grid: [f32; 2],
    ) -> Vec<Option<([Tex; 2], usize)>> {
        let device = self.context.device();
        let largest = device.limits().max_texture_dimension_2d;
        let Some(memory) = self.memories.get_mut(&key) else {
            return Vec::new();
        };
        let declared = &program.manifest().feedback;
        memory.feedback.resize(declared.len(), None);
        for (index, (kept, declared)) in memory.feedback.iter_mut().zip(declared).enumerate() {
            let written = program.writer(index).is_some_and(|writer| active[writer]);
            let size = declared.size.resolve(size, grid, largest);
            if !written {
                *kept = None;
            } else if kept
                .as_ref()
                .is_none_or(|(textures, _)| textures[0].size() != size)
            {
                let new = || {
                    Tex::new(
                        device,
                        "shader feedback",
                        size,
                        gpu_format(declared.format),
                        1,
                    )
                };
                *kept = Some(([new(), new()], 0));
            }
        }
        memory.feedback.clone()
    }

    /// `tex` with smaller copies, made once for an effect.
    fn smaller(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        made: &mut Vec<(u64, Tex)>,
        tex: &Tex,
    ) -> Tex {
        if let Some((_, full)) = made.iter().find(|(id, _)| *id == tex.id) {
            return full.clone();
        }
        let device = self.context.device();
        let full = self
            .blit
            .get_or_insert_with(|| Blit::new(device))
            .with_levels(device, encoder, &mut self.pool, tex);
        made.push((tex.id, full.clone()));
        full
    }

    fn sampler(&mut self, filter: Filter, address: Address) -> wgpu::Sampler {
        let device = self.context.device();
        self.samplers
            .entry((filter, address))
            .or_insert_with(|| {
                let (filter, between) = match filter {
                    Filter::Linear => (wgpu::FilterMode::Linear, wgpu::MipmapFilterMode::Linear),
                    Filter::Nearest => (wgpu::FilterMode::Nearest, wgpu::MipmapFilterMode::Nearest),
                };
                let address = match address {
                    Address::Clamp => wgpu::AddressMode::ClampToEdge,
                    Address::Repeat => wgpu::AddressMode::Repeat,
                    Address::Mirror => wgpu::AddressMode::MirrorRepeat,
                };
                device.create_sampler(&wgpu::SamplerDescriptor {
                    label: Some("shader input"),
                    address_mode_u: address,
                    address_mode_v: address,
                    mag_filter: filter,
                    min_filter: filter,
                    mipmap_filter: between,
                    ..wgpu::SamplerDescriptor::default()
                })
            })
            .clone()
    }

    fn bind(
        &mut self,
        program: &Program,
        pass: usize,
        inputs: &[Input],
        textures: &[Tex],
    ) -> wgpu::BindGroup {
        let mut key = BindKey {
            program: program.id,
            pass,
            textures: [0; MAX_INPUTS],
            buffer: self.uniforms.as_ref().map_or(0, |buffer| buffer.number),
        };
        for (id, tex) in key.textures.iter_mut().zip(textures) {
            *id = tex.id;
        }
        if let Some((bind, seen)) = self.binds.get_mut(&key) {
            *seen = self.frame;
            return bind.clone();
        }
        let samplers: Vec<wgpu::Sampler> = (0..textures.len())
            .map(|at| {
                let (filter, address) = inputs
                    .get(at)
                    .map_or_else(Default::default, |input| (input.filter, input.address));
                self.sampler(filter, address)
            })
            .collect();
        let mut entries = vec![wgpu::BindGroupEntry {
            binding: BINDING_THEME,
            resource: self.theme.as_entire_binding(),
        }];
        if let Some(uniforms) = &self.uniforms {
            let part = |binding, size: usize| wgpu::BindGroupEntry {
                binding,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &uniforms.buffer,
                    offset: 0,
                    size: std::num::NonZeroU64::new(size as u64),
                }),
            };
            let parameters = &program.manifest().parameters;
            let values = ParameterValues::defaults(parameters).to_bytes(parameters);
            entries.push(part(BINDING_FRAME, FrameUniforms::SIZE));
            entries.push(part(BINDING_PARAMETERS, values.len()));
        }
        for ((tex, sampler), binding) in textures
            .iter()
            .zip(&samplers)
            .zip((BINDING_FIRST_INPUT..).step_by(2))
        {
            entries.push(wgpu::BindGroupEntry {
                binding,
                resource: wgpu::BindingResource::TextureView(&tex.view),
            });
            entries.push(wgpu::BindGroupEntry {
                binding: binding + 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            });
        }
        let bind = self
            .context
            .device()
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("shader pass"),
                layout: &program.passes[pass].layout,
                entries: &entries,
            });
        self.binds.insert(key, (bind.clone(), self.frame));
        bind
    }
}

fn shape(chain: &Chain<'_>) -> Shape {
    Shape {
        target: chain.target.clone(),
        effects: chain
            .effects
            .iter()
            .map(|effect| (effect.id, effect.program.id))
            .collect(),
    }
}

/// What an effect reads around what it draws.
fn needed(program: &Program, work: &Work, size: [u32; 2]) -> Region {
    match program.reach(&work.active) {
        Some(reach) if !program.remembers(&work.active) => work.run.widened(reach, size),
        _ => Region::from(everything(size)),
    }
}

/// Where the inputs of an effect's passes come from.
struct Reading<'a> {
    program: &'a Program,
    active: &'a [bool],
    picture: &'a Tex,
    layers: &'a [(Layer, Tex)],
    feedback: &'a [Option<([Tex; 2], usize)>],
    transparent: Tex,
}

impl Reading<'_> {
    /// What `source` is for pass `reader`. A pass that does not run stands for its own first
    /// input.
    fn input(&self, source: InputSource, reader: usize, drawn: &[Option<Tex>]) -> Tex {
        let instead_of = |pass: usize| {
            self.program.manifest().passes[pass]
                .inputs
                .first()
                .map_or_else(
                    || self.transparent.clone(),
                    |input| self.input(input.source, pass, drawn),
                )
        };
        match source {
            InputSource::Layer(Layer::Composition) => self.picture.clone(),
            InputSource::Layer(layer) => self
                .layers
                .iter()
                .find(|(one, _)| *one == layer)
                .map_or_else(|| self.transparent.clone(), |(_, tex)| tex.clone()),
            InputSource::Pass(pass) => drawn[pass].clone().unwrap_or_else(|| instead_of(pass)),
            InputSource::Asset(asset) => self.program.assets[asset].clone(),
            InputSource::Feedback(index) => {
                let writer = self.program.writer(index);
                match (writer, self.feedback.get(index)) {
                    (Some(writer), _) if writer < reader && !self.active[writer] => {
                        instead_of(writer)
                    }
                    (Some(writer), Some(Some((textures, now)))) => {
                        textures[if writer < reader { 1 - *now } else { *now }].clone()
                    }
                    _ => self.transparent.clone(),
                }
            }
        }
    }
}

#[allow(clippy::cast_precision_loss)] // Texture sizes.
fn pass_uniforms(
    given: &FrameUniforms,
    place: &Target,
    window: [u32; 2],
    size: [u32; 2],
    output: &Tex,
    textures: &[Tex],
) -> FrameUniforms {
    let pair = |[width, height]: [u32; 2]| [width as f32, height as f32];
    let with_one = |size| {
        let [width, height] = pair(size);
        [width, height, 1.0]
    };
    let mut uniforms = given.clone();
    uniforms.resolution = with_one(output.size());
    uniforms.channel_time = [given.time; 4];
    for (channel, tex) in uniforms.channel_resolution.iter_mut().zip(textures) {
        *channel = with_one(tex.size());
    }
    uniforms.target_size = pair(size);
    uniforms.target_origin = pair([place.area.x, place.area.y]);
    uniforms.window_size = pair(window);
    uniforms
}

fn draw(
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &wgpu::RenderPipeline,
    (bind, offsets): (&wgpu::BindGroup, &[u32]),
    to: &Tex,
    region: &Region,
    timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
) {
    let size = to.size();
    let load = if region.covers(size) {
        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
    } else {
        wgpu::LoadOp::Load
    };
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("shader pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: &to.target,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
        })],
        timestamp_writes,
        ..wgpu::RenderPassDescriptor::default()
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind, offsets);
    for rect in region.rects() {
        let rect = rect.within(everything(size));
        if !rect.is_empty() {
            pass.set_scissor_rect(rect.x, rect.y, rect.width, rect.height);
            pass.draw(0..3, 0..1);
        }
    }
}

/// Copies `rects`, given as they lie in `to` without its origin.
fn copy(
    encoder: &mut wgpu::CommandEncoder,
    from: &Tex,
    from_origin: [u32; 2],
    to: &Tex,
    to_origin: [u32; 2],
    rects: &[Rect],
) {
    for rect in rects {
        let at = |origin: [u32; 2]| [rect.x + origin[0], rect.y + origin[1]];
        copy_rect(
            encoder,
            from,
            at(from_origin),
            to,
            at(to_origin),
            rect.size(),
        );
    }
}

fn copy_rect(
    encoder: &mut wgpu::CommandEncoder,
    from: &Tex,
    from_at: [u32; 2],
    to: &Tex,
    to_at: [u32; 2],
    [width, height]: [u32; 2],
) {
    let place = |[x, y]: [u32; 2]| wgpu::Origin3d { x, y, z: 0 };
    encoder.copy_texture_to_texture(
        wgpu::TexelCopyTextureInfo {
            origin: place(from_at),
            ..from.texture.as_image_copy()
        },
        wgpu::TexelCopyTextureInfo {
            origin: place(to_at),
            ..to.texture.as_image_copy()
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}
