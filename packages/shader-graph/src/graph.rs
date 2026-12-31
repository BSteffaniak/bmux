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
use crate::plan::{Given, Memory, Work};
use crate::program::{NOTHING, gpu_format, plain};
use crate::textures::{Pool, Tex};
use crate::timing::{Costs, Timing};
use crate::tuned::Tuner;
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
    /// Draws what has less than the target's resolution, such as glow, at half of its own. What
    /// has all of it, such as text, stays as sharp as it is.
    pub lighter: bool,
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

/// What of the frame before does not hold any more.
#[derive(Clone, Copy)]
struct New {
    all: bool,
    theme: bool,
}

/// What decides that everything has to be drawn again.
#[derive(PartialEq, Eq)]
struct Shape {
    target: Target,
    /// Numbers of the effects and their programs.
    effects: Vec<(u64, u64)>,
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
    tuner: Tuner,
    /// Whether to use it.
    tunes: bool,
    /// Size of the picture.
    window: [u32; 2],
    /// Its format.
    composition: wgpu::TextureFormat,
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
            tuner: Tuner::default(),
            tunes: true,
            window: [1, 1],
            composition: wgpu::TextureFormat::Rgba8Unorm,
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
        self.composition = format;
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
        let new = New {
            all: whole,
            theme: self.set_theme(frame.theme),
        };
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
                let drawn = self.pane(encoder, chain, (&shown, &layers), &paned, &damage, new);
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
            if let Some((work, _)) = self.plan(chain, &damage, size, new) {
                self.run(encoder, chain, &work, (&shown, &layers), size, &shaded);
                changed |= work.last().is_some_and(|work| !work.drawn().is_empty());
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
        self.tuner.collect(self.frame);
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

    /// GPU milliseconds of all passes of the last frame whose times are known.
    #[must_use]
    pub const fn last_cost(&self) -> Option<f32> {
        self.costs.last
    }

    /// Waits for the times of the frames submitted so far. Returns the GPU milliseconds of all
    /// passes of the last one, 0 if it had none; `None` where they are not known, as on a GPU
    /// that cannot time passes. For measuring: a window has no time to wait.
    pub fn wait_for_times(&mut self, longest: Duration) -> Option<f32> {
        let timing = self.timing.as_mut()?;
        self.costs.newest = Some(0.0);
        let started = Instant::now();
        while timing.waits() && started.elapsed() < longest {
            timing.collect(&mut self.costs);
        }
        if timing.waits() {
            return None;
        }
        self.costs.newest
    }

    /// Whether to go over to passes with an effect's parameters built in once these stay as they
    /// are, which it does unless told otherwise. They are faster, are ready at no certain frame,
    /// and may round differently: without them, the same frames give the same pixels.
    pub const fn set_tuning(&mut self, on: bool) {
        self.tunes = on;
    }

    /// Whether passes with an effect's parameters built in are there, or cannot be made. Until
    /// then it is slower than it will be.
    #[must_use]
    pub fn is_tuned(&self, key: EffectKey) -> bool {
        self.memories
            .get(&key)
            .is_some_and(|memory| self.tuner.has(memory.program, &memory.values))
    }

    /// How often each pass of an effect ran since the effect was first drawn.
    #[must_use]
    pub fn runs(&self, key: EffectKey) -> Option<Vec<u64>> {
        let memory = self.memories.get(&key)?;
        Some(memory.passes.iter().map(|pass| pass.runs).collect())
    }

    /// The effects that took longer than the budget for too many frames in a row.
    pub fn exceeded(&self) -> impl Iterator<Item = EffectKey> + '_ {
        self.costs.exceeded()
    }

    /// GPU memory of all textures.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        let kept = self.memories.values().flat_map(Memory::textures);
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
        new: New,
    ) -> Vec<Rect> {
        let area = chain.target.area.within(everything(picture.size()));
        let (origin, size) = ([area.x, area.y], area.size());
        let Some((work, read)) = self.plan(chain, &damage.of(area), size, new) else {
            return Vec::new();
        };
        let format = plain(picture.texture.format());
        let device = self.context.device().clone();
        let part = |pool: &mut Pool, encoder: &mut wgpu::CommandEncoder, whole: &Tex| {
            let tex = pool.take(&device, size, format, 1);
            copy(encoder, whole, origin, &tex, [0, 0], read.rects());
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
        let last = work.last().map_or_default(|work| work.drawn().clone());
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
    /// `None`: nothing. Also returns what the chain reads of the picture and its layers.
    fn plan(
        &mut self,
        chain: &Chain<'_>,
        damage: &Region,
        size: [u32; 2],
        new: New,
    ) -> Option<(Vec<Work>, Region)> {
        let largest = self.context.device().limits().max_texture_dimension_2d;
        let mut work: Vec<Work> = chain
            .effects
            .iter()
            .map(|effect| {
                Work::new(
                    effect.program,
                    effect.values,
                    effect.uniforms,
                    effect.lighter,
                    (size, largest),
                )
            })
            .collect();
        let mut picture = damage.clone();
        for (at, effect) in chain.effects.iter().enumerate() {
            let last = at + 1 == work.len();
            // One that stands still is not drawn again for one after it that moves.
            let keep = !last && !work[at].moves && work[at + 1..].iter().any(|work| work.moves);
            let work = &mut work[at];
            work.keeps_picture = last || keep;
            let key = EffectKey {
                pane: chain.target.pane,
                effect: effect.id,
            };
            let format = keep.then(|| plain(self.composition));
            let mut memory = self
                .memories
                .remove(&key)
                .filter(|memory| memory.program == effect.program.id)
                .unwrap_or_else(|| Memory::new(effect.program.id));
            memory.seen = self.frame;
            let empty = self.provide(effect.program, work, &mut memory, (size, format));
            picture = work.look(
                effect.program,
                &mut memory,
                &Given {
                    uniforms: effect.uniforms,
                    bytes: effect.uniforms.to_bytes(),
                    values: effect.values,
                    picture: &picture,
                    layers: damage,
                    anew: new.all,
                    theme_changed: new.theme,
                    empty: &empty,
                },
            );
            self.memories.insert(key, memory);
            if last && !damage.is_empty() {
                // The picture itself was drawn there.
                work.redraw(damage);
            }
        }
        let mut read = Region::default();
        for (work, effect) in work.iter_mut().zip(&chain.effects).rev() {
            read = work.ask(effect.program, &read);
        }
        (!work.iter().all(Work::is_empty)).then_some((work, read))
    }

    /// Makes the textures an effect keeps from frame to frame, and drops those it no longer
    /// needs. Returns which passes have a new one.
    fn provide(
        &self,
        program: &Program,
        work: &Work,
        memory: &mut Memory,
        (size, picture): ([u32; 2], Option<wgpu::TextureFormat>),
    ) -> Vec<bool> {
        let device = self.context.device();
        let manifest = program.manifest();
        let mut empty = vec![false; manifest.passes.len()];
        memory
            .passes
            .resize_with(manifest.passes.len(), Default::default);
        memory.feedback.resize(manifest.feedback.len(), None);
        for (at, pass) in manifest.passes.iter().enumerate() {
            let fits = |tex: &Tex| tex.size() == work.sizes[at];
            let make = |label, format| Tex::new(device, label, work.sizes[at], format, 1);
            if let Output::Feedback(index) = pass.output
                && let Some(kept) = memory.feedback.get_mut(index)
            {
                if !work.active[at] {
                    // It begins empty when the pass is back.
                    *kept = None;
                } else if !kept.as_ref().is_some_and(|(both, _)| fits(&both[0])) {
                    let format = gpu_format(manifest.feedback[index].format);
                    let new = || make("shader feedback", format);
                    *kept = Some(([new(), new()], 0));
                    empty[at] = true;
                }
            }
            let kept = &mut memory.passes[at].kept;
            if !work.keep[at] {
                *kept = None;
            } else if !kept.as_ref().is_some_and(fits) {
                let format = program.texture_format(at, self.composition);
                *kept = Some(make("kept shader pass", format));
                empty[at] = true;
            }
        }
        memory.picture = memory
            .picture
            .take()
            .filter(|tex| tex.size() == size && Some(tex.texture.format()) == picture);
        if let (None, Some(format)) = (&memory.picture, picture) {
            memory.picture = Some(Tex::new(device, "kept shader", size, format, 1));
            empty[work.last] = true;
        }
        empty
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
            let key = EffectKey {
                pane: chain.target.pane,
                effect: effect.id,
            };
            let kept = self
                .memories
                .get(&key)
                .and_then(|memory| memory.picture.clone());
            let keeps = kept.is_some();
            let target = if last {
                to.clone()
            } else {
                kept.unwrap_or_else(|| self.pool.take(&device, size, format, 1))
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
            if !last && !keeps {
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
        if work.is_empty() {
            return;
        }
        let values = self.add_uniforms(|bytes| bytes.extend_from_slice(&work.values));
        let Some(memory) = self.memories.get(&key) else {
            return;
        };
        let feedback = memory.feedback.clone();
        let tuned = if self.tunes {
            self.tuner.of(
                &self.context,
                program,
                (effect.values, &work.values),
                &work.active,
                (memory.steady, self.frame),
            )
        } else {
            None
        };
        // What passes drew in earlier frames is there from the start.
        let kept: Vec<Option<Tex>> = memory.passes.iter().map(|pass| pass.kept.clone()).collect();
        let reading = Reading {
            program,
            work,
            picture,
            layers,
            feedback: &feedback,
            transparent: self.transparent.clone(),
        };
        let mut drawn = kept.clone();
        let mut lent: Vec<Tex> = Vec::new();
        let mut smaller: Vec<(u64, Tex)> = Vec::new();
        for (at, pass) in manifest.passes.iter().enumerate() {
            let region = &work.run[at];
            if region.is_empty() {
                continue;
            }
            let output = match pass.output {
                _ if at == work.last => target.clone(),
                Output::Target => continue,
                Output::Feedback(index) => {
                    let Some(Some((textures, now))) = feedback.get(index) else {
                        continue;
                    };
                    textures[1 - *now].clone()
                }
                Output::Texture => kept[at].clone().unwrap_or_else(|| {
                    let tex = self.pool.take(
                        self.context.device(),
                        work.sizes[at],
                        program.texture_format(at, target.texture.format()),
                        1,
                    );
                    lent.push(tex.clone());
                    tex
                }),
            };
            let mut textures = self.inputs(encoder, &reading, at, &drawn, &mut smaller);
            textures.resize(program.passes[at].inputs, self.transparent.clone());
            let mut uniforms = pass_uniforms(
                effect.uniforms,
                place,
                self.window,
                size,
                &output,
                &textures,
            );
            if let Some(delta) = work.delta[at] {
                uniforms.time_delta = delta;
            }
            let uniforms = self.add_uniforms(|bytes| bytes.extend(uniforms.to_bytes()));
            let bind = self.bind(program, at, &pass.inputs, &textures);
            let region = region.scaled(size, output.size());
            let writes = self.timing.as_mut().and_then(|timing| timing.pass(key, at));
            let tuned = tuned.as_ref().and_then(|tuned| tuned.get(at)?.as_ref());
            draw(
                encoder,
                tuned.unwrap_or(&program.passes[at].pipeline),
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
            memory.ran(program, work);
        }
    }

    /// The textures that pass `at` reads.
    fn inputs(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        reading: &Reading<'_>,
        at: usize,
        drawn: &[Option<Tex>],
        smaller: &mut Vec<(u64, Tex)>,
    ) -> Vec<Tex> {
        reading.program.manifest().passes[at]
            .inputs
            .iter()
            .map(|input| {
                let tex = reading.input(input.source, at, drawn);
                if input.mipmaps {
                    self.smaller(encoder, smaller, &tex)
                } else {
                    tex
                }
            })
            .collect()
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

/// Where the inputs of an effect's passes come from.
struct Reading<'a> {
    program: &'a Program,
    work: &'a Work,
    picture: &'a Tex,
    layers: &'a [(Layer, Tex)],
    feedback: &'a [Option<([Tex; 2], usize)>],
    transparent: Tex,
}

impl Reading<'_> {
    /// What `source` is for pass `reader`.
    fn input(&self, source: InputSource, reader: usize, drawn: &[Option<Tex>]) -> Tex {
        let (source, reader) = self.program.source(&self.work.active, source, reader);
        let found = match source {
            NOTHING => None,
            InputSource::Layer(Layer::Composition) => Some(self.picture),
            InputSource::Layer(layer) => self
                .layers
                .iter()
                .find(|(one, _)| *one == layer)
                .map(|(_, tex)| tex),
            InputSource::Pass(pass) => drawn[pass].as_ref(),
            InputSource::Asset(asset) => self.program.assets.get(asset),
            InputSource::Feedback(index) => {
                let new = self
                    .program
                    .writer(index)
                    .is_some_and(|writer| writer < reader && !self.work.run[writer].is_empty());
                self.feedback
                    .get(index)
                    .and_then(Option::as_ref)
                    .map(|(both, now)| &both[if new { 1 - *now } else { *now }])
            }
        };
        found.unwrap_or(&self.transparent).clone()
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
