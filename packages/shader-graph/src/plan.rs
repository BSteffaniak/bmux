//! What of each pass has to be drawn: nothing while all it reads is as it was.
//!
//! [`Work::look`] goes through an effect's passes from first to last and finds what their
//! results differ in from the frame before. [`Work::ask`] goes back from the target and adds
//! what has to be there to draw that. A pass draws less than the target in three cases:
//!
//! - Its result is kept, because others move while it stands still, or it is the target.
//! - It writes a feedback buffer and says when that settles.
//! - Nobody reads the rest of it.

use bmux_render_shaders::{
    BoundWarp, FrameUniforms, InputSource, Layer, Output, ParameterValues, Pass, Size,
};

use crate::program::Program;
use crate::textures::Tex;
use crate::{Rect, Region};

/// A slow change, as of an average over minutes, is brought to its readers in as many parts,
/// one a frame: nobody sees it, and no frame takes longer for it.
const STRIPS: u32 = 16;
/// Parts of a feedback buffer that settle by themselves. More become one.
const MAX_SETTLING: usize = 16;

/// What a pass left behind.
#[derive(Default)]
pub struct PassMemory {
    /// Its result, if that is kept.
    pub kept: Option<Tex>,
    /// Parts of its feedback buffer that still change, with the seconds they go on.
    settling: Vec<(Rect, f32)>,
    /// What its last run changed: that is missing in the other one of its two textures.
    last: Region,
    /// Seconds since it ran, for one that does not run every time.
    waited: f32,
    /// Seconds until it has settled, for the same.
    left: f32,
    /// Parts that a slow change has not reached yet, and the next of them.
    strips: u32,
    strip: u32,
    /// How often it ran.
    pub runs: u64,
}

/// An effect, from frame to frame.
pub struct Memory {
    pub program: u64,
    pub uniforms: Vec<u8>,
    pub values: Vec<u8>,
    lighter: bool,
    /// Frames since the values changed.
    pub steady: u32,
    /// For each feedback buffer in use, two textures and which one was written last.
    pub feedback: Vec<Option<([Tex; 2], usize)>>,
    pub passes: Vec<PassMemory>,
    /// What the effect drew, if that is kept for the ones after it.
    pub picture: Option<Tex>,
    pub seen: u64,
}

impl Memory {
    /// Notes that the passes of `work` ran: what they wrote is what the next frame reads.
    pub fn ran(&mut self, program: &Program, work: &Work) {
        for (pass, run) in self.passes.iter_mut().zip(&work.run) {
            pass.runs += u64::from(!run.is_empty());
        }
        for (index, kept) in self.feedback.iter_mut().enumerate() {
            let wrote = |at: usize| !work.run[at].is_empty();
            if let Some((_, now)) = kept
                && program.writer(index).is_some_and(wrote)
            {
                *now = 1 - *now;
            }
        }
    }

    pub const fn new(program: u64) -> Self {
        Self {
            program,
            uniforms: Vec::new(),
            values: Vec::new(),
            lighter: false,
            steady: 0,
            feedback: Vec::new(),
            passes: Vec::new(),
            picture: None,
            seen: 0,
        }
    }

    pub fn textures(&self) -> impl Iterator<Item = &Tex> {
        let feedback = self.feedback.iter().flatten().flat_map(|(both, _)| both);
        let passes = self.passes.iter().filter_map(|pass| pass.kept.as_ref());
        feedback.chain(passes).chain(&self.picture)
    }
}

/// The size something is drawn at: half of its own if that is less than the target's anyway.
fn lightened(size: Size, lighter: bool) -> Size {
    match size {
        Size::Scale(scale) if lighter && scale < 1.0 => Size::Scale(scale * 0.5),
        size => size,
    }
}

/// What an effect is given in a frame.
pub struct Given<'a> {
    pub uniforms: &'a FrameUniforms,
    /// The same as bytes.
    pub bytes: Vec<u8>,
    pub values: &'a ParameterValues,
    /// What of the picture it reads differs from the frame before, and of the layers.
    pub picture: &'a Region,
    pub layers: &'a Region,
    /// Nothing of the frame before holds.
    pub anew: bool,
    pub theme_changed: bool,
    /// For each pass, whether its texture is new.
    pub empty: &'a [bool],
}

/// What one effect of a chain has to do.
pub struct Work {
    pub active: Vec<bool>,
    pub values: Vec<u8>,
    /// The pass that draws the target.
    pub last: usize,
    /// Size of each pass's texture.
    pub sizes: Vec<[u32; 2]>,
    /// Passes whose result stays for the next frame.
    pub keep: Vec<bool>,
    /// Whether the effect's own result stays: as the last of its chain, or for the ones after it.
    pub keeps_picture: bool,
    /// Per pass, in pixels of the target: what differs from the frame before.
    changed: Vec<Region>,
    /// Per pass, in pixels of the target: what it draws.
    pub run: Vec<Region>,
    /// `time_delta` of passes that do not run every time.
    pub delta: Vec<Option<f32>>,
    /// Whether anything in it moves by itself.
    pub moves: bool,
    warp: BoundWarp,
    lighter: bool,
    size: [u32; 2],
}

impl Work {
    pub fn new(
        program: &Program,
        values: &ParameterValues,
        uniforms: &FrameUniforms,
        lighter: bool,
        (size, largest): ([u32; 2], u32),
    ) -> Self {
        let manifest = program.manifest();
        let active: Vec<bool> = manifest
            .passes
            .iter()
            .map(|pass| pass.when.holds(values))
            .collect();
        let count = active.len();
        let grid = uniforms.grid_size;
        let moving = program.moving(&active);
        let moves = moving.contains(&true);
        let last = program.last(&active);
        let sized = FrameUniforms {
            #[allow(clippy::cast_precision_loss)] // Texture sizes.
            target_size: size.map(|side| side as f32),
            ..uniforms.clone()
        };
        let resolve = |own: Size| lightened(own, lighter).resolve(size, grid, largest);
        Self {
            last,
            sizes: manifest
                .passes
                .iter()
                .map(|pass| match pass.output {
                    Output::Target => size,
                    Output::Texture => resolve(pass.size),
                    Output::Feedback(index) => manifest
                        .feedback
                        .get(index)
                        .map_or(size, |one| resolve(one.size)),
                })
                .collect(),
            keep: (0..count)
                .map(|at| {
                    moves
                        && active[at]
                        && !moving[at]
                        && at != last
                        && manifest.passes[at].output == Output::Texture
                })
                .collect(),
            keeps_picture: false,
            changed: vec![Region::default(); count],
            run: vec![Region::default(); count],
            delta: vec![None; count],
            moves,
            warp: manifest.warp.bind(&manifest.parameters, values, &sized),
            values: values.to_bytes(&manifest.parameters),
            active,
            lighter,
            size,
        }
    }

    /// How far pass `at` reads around what it draws, in pixels of the target.
    fn reach(&self, program: &Program, at: usize) -> Option<u32> {
        let manifest = program.manifest();
        let pass = &manifest.passes[at];
        let own = match pass.output {
            Output::Target => return pass.reach,
            Output::Texture => pass.size,
            Output::Feedback(index) => manifest.feedback.get(index)?.size,
        };
        let wider = 1 + u32::from(lightened(own, self.lighter) != own);
        Some(pass.reach?.saturating_mul(wider))
    }

    fn all(&self) -> Region {
        Region::from(Rect::of_size(self.size))
    }

    /// What of pass `at` can differ when `region` of something it reads does.
    fn spread(&self, program: &Program, at: usize, region: &Region) -> Region {
        let pass = &program.manifest().passes[at];
        match self.reach(program, at) {
            _ if region.is_empty() => Region::default(),
            Some(reach) if pass.warped => shown(&self.warp, region, reach, self.size),
            Some(reach) => region.widened(reach, self.size),
            None => self.all(),
        }
    }

    /// What pass `at` reads to draw `region`.
    fn reads(&self, program: &Program, at: usize, region: &Region) -> Region {
        let pass = &program.manifest().passes[at];
        let Some(reach) = self.reach(program, at) else {
            return self.all();
        };
        // Whole texels are drawn, and one more on each side.
        let texel = self
            .size
            .iter()
            .zip(self.sizes[at])
            .map(|(whole, own)| whole.div_ceil(own.max(1)))
            .max()
            .unwrap_or(1);
        let reach = reach.saturating_add(if texel > 1 { texel * 2 } else { 0 });
        if pass.warped {
            read(&self.warp, region, reach, self.size)
        } else {
            region.widened(reach, self.size)
        }
    }

    /// Finds out what differs from the frame before. Returns that for the effect's result.
    pub fn look(&mut self, program: &Program, memory: &mut Memory, given: &Given<'_>) -> Region {
        let manifest = program.manifest();
        let anew = given.anew
            || memory.values != self.values
            || memory.lighter != self.lighter
            || memory.uniforms.is_empty();
        memory.lighter = self.lighter;
        let differs = |at: usize| {
            given.theme_changed && program.passes[at].theme
                || program.passes[at]
                    .fields
                    .iter()
                    .any(|field| memory.uniforms[field.clone()] != given.bytes[field.clone()])
        };
        let differs: Vec<bool> = (0..self.active.len())
            .map(|at| self.active[at] && !anew && differs(at))
            .collect();
        let moving = given.uniforms.animating != 0;
        let stirred = anew
            || moving
            || differs.contains(&true)
            || given.empty.contains(&true)
            || !given.picture.is_empty()
            || !given.layers.is_empty();
        memory.steady = if memory.values == self.values {
            memory.steady.saturating_add(1)
        } else {
            0
        };
        memory.uniforms.clone_from(&given.bytes);
        memory.values.clone_from(&self.values);
        if !stirred {
            return Region::default();
        }
        for (at, pass) in manifest.passes.iter().enumerate() {
            if !self.active[at] {
                let runs = memory.passes[at].runs;
                memory.passes[at] = PassMemory {
                    runs,
                    ..PassMemory::default()
                };
                continue;
            }
            let anew = anew || differs[at] || given.empty[at];
            let (mut fresh, slow) = if anew {
                (self.all(), false)
            } else {
                self.fresh(program, at, given)
            };
            let memory = &mut memory.passes[at];
            if let Output::Feedback(_) = pass.output {
                self.remember(pass, at, memory, given, (&fresh, anew));
                continue;
            }
            if slow {
                memory.strips = STRIPS;
            }
            if fresh.covers(self.size) {
                memory.strips = 0;
            } else if memory.strips > 0 {
                fresh.add(strip(memory.strip, self.size));
                memory.strip = (memory.strip + 1) % STRIPS;
                memory.strips -= 1;
            }
            self.changed[at] = fresh;
        }
        self.changed[self.last].clone()
    }

    /// What of the inputs of pass `at` is new to it, and whether an average it may follow
    /// slowly is.
    fn fresh(&self, program: &Program, at: usize, given: &Given<'_>) -> (Region, bool) {
        let manifest = program.manifest();
        let mut fresh = Region::default();
        let mut slow = false;
        for input in &manifest.passes[at].inputs {
            if fresh.covers(self.size) {
                break;
            }
            let from = match program.source(&self.active, input.source, at) {
                (InputSource::Layer(Layer::Composition), _) => given.picture.clone(),
                (InputSource::Layer(_), _) => given.layers.clone(),
                (InputSource::Asset(_), _) => continue,
                (InputSource::Pass(from), _) => self.changed[from].clone(),
                (InputSource::Feedback(index), _)
                    if manifest.passes[at].output == Output::Feedback(index) =>
                {
                    continue;
                }
                (InputSource::Feedback(index), reader) => match program.writer(index) {
                    Some(writer) if writer < reader => {
                        if manifest.passes[writer].every.is_some()
                            && self.stays(at)
                            && !input.mipmaps
                        {
                            slow |= !self.changed[writer].is_empty();
                            continue;
                        }
                        self.changed[writer].clone()
                    }
                    // It is read before it is written: what is new came a frame ago.
                    Some(_) => self.all(),
                    None => continue,
                },
            };
            let from = if input.mipmaps && !from.is_empty() {
                self.all()
            } else {
                self.spread(program, at, &from)
            };
            fresh.extend(&from);
        }
        (fresh, slow)
    }

    /// Works out where a pass that draws a feedback buffer runs, given what is new to it and
    /// whether it has to draw everything again.
    fn remember(
        &mut self,
        pass: &Pass,
        at: usize,
        memory: &mut PassMemory,
        given: &Given<'_>,
        (fresh, anew): (&Region, bool),
    ) {
        let step = given.uniforms.time_delta.max(0.0);
        let settles = pass.settles.as_ref().map(|time| time.seconds(given.values));
        if let Some(every) = &pass.every {
            let every = every.seconds(given.values);
            if !fresh.is_empty() {
                memory.left = settles.unwrap_or(f32::INFINITY);
            }
            memory.waited += step;
            if anew || (memory.waited >= every && memory.left > 0.0) {
                self.delta[at] = Some(memory.waited);
                memory.left -= memory.waited;
                memory.waited = 0.0;
                self.run[at] = self.all();
                self.changed[at] = self.all();
            }
        } else if let Some(settles) = settles {
            self.changed[at] = memory.settle(fresh, settles, step, self.size);
            if !self.changed[at].is_empty() {
                self.run[at] = self.changed[at].clone();
                self.run[at].extend(&memory.last);
                memory.last = self.changed[at].clone();
            }
        } else {
            self.run[at] = self.all();
            self.changed[at] = self.all();
        }
    }

    /// Whether what pass `at` drew before is still there.
    fn stays(&self, at: usize) -> bool {
        self.keep[at] || (at == self.last && self.keeps_picture)
    }

    /// Works out what each pass draws, given what those after the effect read of it. Returns
    /// what the effect reads of the picture and the layers.
    pub fn ask(&mut self, program: &Program, wanted: &Region) -> Region {
        let manifest = program.manifest();
        let mut picture = Region::default();
        let mut needed = vec![Region::default(); self.active.len()];
        needed[self.last].extend(wanted);
        for (at, pass) in manifest.passes.iter().enumerate().rev() {
            if !self.active[at] {
                continue;
            }
            if !matches!(pass.output, Output::Feedback(_)) {
                self.run[at] = if self.stays(at) {
                    self.changed[at].clone()
                } else {
                    std::mem::take(&mut needed[at])
                };
            }
            if self.run[at].is_empty() {
                continue;
            }
            let reads = self.reads(program, at, &self.run[at]);
            for input in &pass.inputs {
                let of = match program.source(&self.active, input.source, at).0 {
                    InputSource::Layer(_) => &mut picture,
                    InputSource::Pass(from) => &mut needed[from],
                    InputSource::Asset(_) | InputSource::Feedback(_) => continue,
                };
                if input.mipmaps {
                    of.add(Rect::of_size(self.size));
                } else {
                    of.extend(&reads);
                }
            }
        }
        picture
    }

    /// Draws `region` of the result, too, whether or not the effect reads what changed there.
    pub fn redraw(&mut self, region: &Region) {
        self.changed[self.last].extend(region);
    }

    pub fn is_empty(&self) -> bool {
        self.run.iter().all(Region::is_empty)
    }

    /// What of the target it draws.
    pub fn drawn(&self) -> &Region {
        &self.run[self.last]
    }
}

impl PassMemory {
    /// What is not settled, now that `fresh` changed and `step` seconds went by.
    fn settle(&mut self, fresh: &Region, settles: f32, step: f32, size: [u32; 2]) -> Region {
        if fresh.covers(size) {
            self.settling.clear();
        }
        for rect in fresh.rects() {
            self.settling
                .retain(|(one, _)| one.within(*rect).size() != one.size());
            self.settling.push((*rect, settles));
        }
        if self.settling.len() > MAX_SETTLING {
            let longest = self
                .settling
                .iter()
                .map(|(_, left)| *left)
                .fold(0.0, f32::max);
            let all: Region = self.settling.iter().map(|(rect, _)| *rect).collect();
            self.settling = all.rects().iter().map(|rect| (*rect, longest)).collect();
        }
        let region = self.settling.iter().map(|(rect, _)| *rect).collect();
        self.settling.retain_mut(|(_, left)| {
            *left -= step;
            *left > 0.0
        });
        region
    }
}

fn strip(at: u32, [width, height]: [u32; 2]) -> Rect {
    let row = |at: u32| {
        let row = u64::from(height) * u64::from(at) / u64::from(STRIPS);
        u32::try_from(row).unwrap_or(height)
    };
    Rect::new(0, row(at), width, row(at + 1) - row(at))
}

/// Points along the edge of a rectangle, seen as parts of `size`.
#[allow(clippy::cast_precision_loss)] // Texture sizes.
fn edge(rect: Rect, size: [u32; 2]) -> impl Iterator<Item = [f32; 2]> {
    const STEPS: u8 = 16;
    let part = |at: u32, side: u32| at as f32 / side.max(1) as f32;
    let (left, top) = (part(rect.x, size[0]), part(rect.y, size[1]));
    let (right, bottom) = (
        part(rect.x + rect.width, size[0]),
        part(rect.y + rect.height, size[1]),
    );
    (0..=STEPS).flat_map(move |step| {
        let along = f32::from(step) / f32::from(STEPS);
        let x = (right - left).mul_add(along, left);
        let y = (bottom - top).mul_add(along, top);
        [[x, top], [x, bottom], [left, y], [right, y]]
    })
}

/// The least and the greatest of `points` along each axis.
fn bounds(points: impl Iterator<Item = [f32; 2]>) -> ([f32; 2], [f32; 2]) {
    points.fold(
        ([f32::INFINITY; 2], [f32::NEG_INFINITY; 2]),
        |(low, high), point| {
            (
                [low[0].min(point[0]), low[1].min(point[1])],
                [high[0].max(point[0]), high[1].max(point[1])],
            )
        },
    )
}

/// Whole pixels around parts of `size`, with two more for what lies between the points.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)] // Texture sizes; what is outside is cut off.
fn pixels(low: [f32; 2], high: [f32; 2], size: [u32; 2]) -> Rect {
    let axis = |at: usize| {
        let length = size[at] as f32;
        let start = ((low[at] * length).floor() - 2.0).max(0.0) as u32;
        let end = ((high[at] * length).ceil() + 2.0).clamp(0.0, length) as u32;
        (start, end.saturating_sub(start))
    };
    let ((x, width), (y, height)) = (axis(0), axis(1));
    Rect::new(x, y, width, height)
}

/// Where on the glass a change of `region` of the content can be seen by a pass that reads
/// `reach` pixels around what the warp has there. Beside the content, a pass sees its edge.
fn shown(warp: &BoundWarp, region: &Region, reach: u32, size: [u32; 2]) -> Region {
    let place = |rect: &Rect| {
        let (mut low, mut high) = bounds(edge(*rect, size).map(|point| warp.shown_at(point)));
        for (at, (start, length)) in [(rect.x, rect.width), (rect.y, rect.height)]
            .into_iter()
            .enumerate()
        {
            if start == 0 {
                low[at] = 0.0;
            }
            if start + length >= size[at] {
                high[at] = 1.0;
            }
        }
        pixels(low, high, size)
    };
    region
        .widened(reach, size)
        .rects()
        .iter()
        .map(place)
        .collect()
}

/// What of the content such a pass reads to draw `region` of the glass. Beside the content, it
/// may read its mirror image.
fn read(warp: &BoundWarp, region: &Region, reach: u32, size: [u32; 2]) -> Region {
    let place = |rect: &Rect| {
        let (mut low, mut high) = bounds(edge(*rect, size).map(|point| warp.content_at(point)));
        for (low, high) in low.iter_mut().zip(&mut high) {
            let (start, end) = (*low, *high);
            *low = start.min(2.0 - end).clamp(0.0, 1.0);
            *high = end.max(-start).clamp(0.0, 1.0);
        }
        pixels(low, high, size)
    };
    let places: Region = region.rects().iter().map(place).collect();
    places.widened(reach, size)
}

#[cfg(test)]
mod tests {
    use bmux_render_shaders::{Warp, WarpKind, WarpScalar};

    use super::*;

    const SIZE: [u32; 2] = [800, 600];

    fn tube() -> BoundWarp {
        Warp(vec![
            WarpKind::ScaleOffset {
                scale: WarpScalar::Fixed(0.9),
                offset_x: WarpScalar::Fixed(0.03),
                offset_y: WarpScalar::Fixed(-0.02),
            },
            WarpKind::Barrel {
                amount: WarpScalar::Fixed(0.18),
            },
        ])
        .bind(&[], &ParameterValues::default(), &FrameUniforms::default())
    }

    fn holds(region: &Region, x: u32, y: u32) -> bool {
        let point = Rect::new(x, y, 1, 1);
        region
            .rects()
            .iter()
            .any(|rect| !rect.within(point).is_empty())
    }

    /// Every pixel that reads a changed one is found, and every one it reads.
    #[test]
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )] // Pixels of a small picture.
    fn regions_go_through_a_warp_both_ways() {
        let warp = tube();
        let part = Rect::new(200, 100, 60, 40);
        let seen = shown(&warp, &Region::from(part), 10, SIZE);
        assert!(
            !seen.covers([400, 300]) && seen.rects()[0].width < 120,
            "{seen:?}"
        );
        let corner = shown(&warp, &Region::from(Rect::new(0, 0, 5, 5)), 10, SIZE);
        assert!(holds(&corner, 0, 0));
        let drawn = Rect::new(20, 30, 90, 70);
        let reads = read(&warp, &Region::from(drawn), 10, SIZE);
        for y in 0..SIZE[1] {
            for x in 0..SIZE[0] {
                let glass = [
                    (x as f32 + 0.5) / SIZE[0] as f32,
                    (y as f32 + 0.5) / SIZE[1] as f32,
                ];
                let [u, v] = warp.content_at(glass);
                if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                    continue;
                }
                let at = Rect::new(
                    (u * SIZE[0] as f32) as u32,
                    (v * SIZE[1] as f32) as u32,
                    1,
                    1,
                );
                let near = Region::from(at).widened(10, SIZE).rects()[0];
                if !near.within(part).is_empty() {
                    assert!(holds(&seen, x, y), "{x},{y} shows {at:?}");
                }
                if !drawn.within(Rect::new(x, y, 1, 1)).is_empty() {
                    let covered = reads.rects().iter().any(|one| near.within(*one) == near);
                    assert!(covered, "{x},{y} reads {near:?}, not in {reads:?}");
                }
            }
        }
    }

    #[test]
    fn a_part_settles_after_its_own_time() {
        let mut memory = PassMemory::default();
        let (one, two) = (Rect::new(0, 0, 10, 10), Rect::new(50, 50, 10, 10));
        let none = Region::default();
        let mut step = |fresh: &Region| memory.settle(fresh, 0.35, 0.1, SIZE);
        assert_eq!(step(&Region::from(one)).rects(), [one]);
        assert_eq!(step(&none).rects(), [one]);
        assert_eq!(step(&Region::from(two)).rects(), [one, two]);
        assert_eq!(step(&none).rects(), [one, two]);
        assert_eq!(step(&none).rects(), [two]);
        assert_eq!(step(&none).rects(), [two]);
        assert!(step(&none).is_empty());
        for at in 0..40 {
            step(&Region::from(Rect::new(at * 12, 0, 10, 10)));
        }
        assert!(memory.settling.len() <= MAX_SETTLING);
    }

    #[test]
    fn strips_cover_everything() {
        for size in [[10, 600], [10, 7], [10, 16]] {
            let rows: u32 = (0..STRIPS).map(|at| strip(at, size).height).sum();
            assert_eq!(rows, size[1]);
        }
    }
}
