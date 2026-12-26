//! A frame's draws recorded instead of drawn: the [`SceneList`] a
//! [`RenderBackend`](super::RenderBackend) draws, and the [`Recorder`] that fills it.

use std::ops::Range;
use std::sync::Arc;

use bmux_tui::geometry::Size;

use super::asset::{Asset, AssetKey, MeshRef, TextureRef};
use super::effects::{PointLight, Sprite, Streak};
use super::finish::{Background, ColorGrade, Finish, SpeedLines};
use super::raster::{Instance, Placed};
use super::shade::Effect;
use super::standing::Standing;
use super::texture::{TextureMaterial, TexturedQuad};
use super::view::{Environment, View};

/// One recorded draw.
///
/// Every kind a backend must draw is a variant: matching on it without a wildcard makes the
/// compiler point at a backend that misses one.
#[derive(Debug, Clone)]
pub enum Draw {
    /// A mesh ([`Recorder::draw`], [`Recorder::draw_dithered`]).
    Mesh(MeshDraw),
    /// A textured quad ([`Recorder::draw_textured`]).
    Quad(QuadDraw),
    /// A sprite ([`Recorder::draw_sprite`]).
    Sprite(Sprite),
    /// A streak ([`Recorder::draw_streak`]).
    Streak(Streak),
}

/// A mesh to draw.
#[derive(Debug, Clone)]
pub struct MeshDraw {
    /// The mesh.
    pub mesh: MeshRef,
    /// Where it stands and its tint.
    pub instance: Instance,
    /// The share of its pixels kept, in `[0, 1]` (see
    /// [`Rasterizer::draw_dithered`](super::Rasterizer::draw_dithered)).
    pub coverage: f64,
}

/// A textured quad to draw.
#[derive(Debug, Clone)]
pub struct QuadDraw {
    /// Where it stands and what part of the texture it shows.
    pub quad: TexturedQuad,
    /// The texture.
    pub texture: TextureRef,
    /// How it is lit, wrapped and tested.
    pub material: TextureMaterial,
    /// The tag written into its pixels.
    pub tag: u32,
}

/// Draws that stay from frame to frame: a room, a terrain tile, whatever stands still.
///
/// Recorded once and then given to each frame whole ([`Recorder::part`]), which costs nearly
/// nothing, and lets a backend keep what it made of them. A backend that sees the same parts
/// from the same place again may not even draw them.
///
/// The CPU keeps where a part's meshes lie in the world, from the first frame that shows them
/// until the part and its clones are dropped or it is recorded anew: some 40 bytes a triangle of
/// terrain. All parts of the process together keep at most 32 MB, first come, first served:
/// nothing kept makes way for another part. Past that, a mesh looks the same and is drawn at the
/// cost of one outside of parts, until dropped parts make room. So let go of parts far away, and
/// record what changes with every frame into the frame instead.
///
/// It is an [`Asset`]: clones share it, and [`Self::update`] records a change under a new
/// version.
#[derive(Debug, Clone, Default)]
pub struct Part(Asset<Recorded>);

/// What a part holds.
#[derive(Debug, Clone, Default)]
struct Recorded {
    draws: Vec<Draw>,
    /// Where they lie, worked out when they are drawn.
    standing: Standing,
}

impl Part {
    /// The part of what `record` draws into it.
    #[must_use]
    pub fn record(record: impl FnOnce(&mut PartRecorder<'_>)) -> Self {
        let mut draws = Vec::new();
        record(&mut PartRecorder(&mut draws));
        Self(Asset::new(Recorded {
            draws,
            standing: Standing::default(),
        }))
    }

    /// Record it again, from nothing.
    pub fn update(&mut self, record: impl FnOnce(&mut PartRecorder<'_>)) {
        self.0.update(|recorded| {
            recorded.standing = Standing::default();
            recorded.draws.clear();
            record(&mut PartRecorder(&mut recorded.draws));
        });
    }

    /// Its identity and the version of its draws.
    #[must_use]
    pub fn key(&self) -> AssetKey {
        self.0.key()
    }

    /// Its draws, in the order they were recorded.
    #[must_use]
    pub fn draws(&self) -> &[Draw] {
        &self.0.draws
    }
}

/// Draws of a scene that lie together.
pub(super) struct Run<'s> {
    /// The number of the first in the order of [`SceneList::all_draws`].
    pub first: usize,
    pub draws: &'s [Draw],
    /// The part they are of, and which of its draws is the first.
    part: Option<(&'s Part, usize)>,
}

impl<'s> Run<'s> {
    /// Where `draw`, the run's `index`th, lies in the world, if its part keeps that.
    pub(super) fn placed(&self, index: usize, draw: &MeshDraw, view: &View) -> Option<&'s Placed> {
        let (part, start) = self.part?;
        let Recorded { draws, standing } = &*part.0;
        standing.placed(start + index, draws.len(), draw, view)
    }
}

/// Records a [`Part`]: a [`Recorder`]'s methods that draw.
#[derive(Debug)]
pub struct PartRecorder<'p>(&'p mut Vec<Draw>);

/// The methods that record a draw, the same for a frame and for a part.
macro_rules! draws {
    () => {
        /// Record `mesh` through `instance` (see [`Rasterizer::draw`](super::Rasterizer::draw)).
        pub fn draw(&mut self, mesh: &MeshRef, instance: &Instance) {
            self.draw_dithered(mesh, instance, 1.0);
        }

        /// Record `mesh` once through each of `instances`, in their order: the same as as many
        /// [`Self::draw`]s, and the way to say it that a backend draws fastest.
        pub fn draw_many(&mut self, mesh: &MeshRef, instances: impl IntoIterator<Item = Instance>) {
            self.extend(instances.into_iter().map(|instance| {
                Draw::Mesh(MeshDraw {
                    mesh: mesh.clone(),
                    instance,
                    coverage: 1.0,
                })
            }));
        }

        /// Record `mesh` through `instance`, keeping `coverage` of its pixels (see
        /// [`Rasterizer::draw_dithered`](super::Rasterizer::draw_dithered)).
        pub fn draw_dithered(&mut self, mesh: &MeshRef, instance: &Instance, coverage: f64) {
            self.push(Draw::Mesh(MeshDraw {
                mesh: mesh.clone(),
                instance: *instance,
                coverage,
            }));
        }

        /// Record `texture` on `quad`, tagged `tag` (see
        /// [`Rasterizer::draw_textured`](super::Rasterizer::draw_textured)).
        pub fn draw_textured(
            &mut self,
            quad: &TexturedQuad,
            texture: &TextureRef,
            material: &TextureMaterial,
            tag: u32,
        ) {
            self.push(Draw::Quad(QuadDraw {
                quad: *quad,
                texture: texture.clone(),
                material: *material,
                tag,
            }));
        }

        /// Record `sprite` (see [`Rasterizer::draw_sprite`](super::Rasterizer::draw_sprite)).
        pub fn draw_sprite(&mut self, sprite: &Sprite) {
            self.push(Draw::Sprite(*sprite));
        }

        /// Record `streak` (see [`Rasterizer::draw_streak`](super::Rasterizer::draw_streak)).
        pub fn draw_streak(&mut self, streak: &Streak) {
            self.push(Draw::Streak(*streak));
        }
    };
}

impl PartRecorder<'_> {
    draws!();

    fn push(&mut self, draw: Draw) {
        self.0.push(draw);
    }

    fn extend(&mut self, draws: impl Iterator<Item = Draw>) {
        self.0.extend(draws);
    }
}

/// Everything one frame is drawn from: plain data that borrows nothing, so a backend can draw
/// it on another thread, after the caller moved on, or a second time elsewhere.
///
/// What it means is what [`Rasterizer`](super::Rasterizer) does with the same calls:
///
/// 1. every pixel starts as the environment's sky, nothing drawn there;
/// 2. the parts, in order, then the draws, in order: a pixel is written when strictly nearer than what it holds, so of
///    two draws at one depth the first stays;
/// 3. the lights, all at once, over what was drawn;
/// 4. the fog;
/// 5. on the way out (into cells or an image, not into a
///    [`FrameBuffer`](super::FrameBuffer)), the [`Finish`].
#[derive(Debug, Clone, Default)]
pub struct SceneList {
    cells: Size,
    pixels: Size,
    view: Option<View>,
    environment: Environment,
    parts: Vec<Part>,
    draws: Vec<Draw>,
    lights: Vec<PointLight>,
    finish: Finish,
}

impl SceneList {
    /// The viewport in cells.
    #[must_use]
    pub const fn cells(&self) -> Size {
        self.cells
    }

    /// The size it is drawn at, in pixels.
    #[must_use]
    pub const fn pixels(&self) -> Size {
        self.pixels
    }

    /// Where it is seen from; `None` when the camera had no view, and only the background shows.
    #[must_use]
    pub const fn view(&self) -> Option<&View> {
        self.view.as_ref()
    }

    /// The sky, the light and the fog.
    #[must_use]
    pub const fn environment(&self) -> &Environment {
        &self.environment
    }

    /// The parts, in the order they were recorded. All of them are drawn before the first of
    /// [`Self::draws`].
    #[must_use]
    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// The draws that are in no part, in the order they were recorded.
    #[must_use]
    pub fn draws(&self) -> &[Draw] {
        &self.draws
    }

    /// Every draw in the order it is drawn: the parts', then the others.
    pub fn all_draws(&self) -> impl Iterator<Item = &Draw> {
        let parts = self.parts.iter().flat_map(Part::draws);
        parts.chain(&self.draws)
    }

    /// How many draws the parts have.
    pub(super) fn part_draws(&self) -> usize {
        self.parts.iter().map(|part| part.draws().len()).sum()
    }

    /// The draws numbered `range` in the order of [`Self::all_draws`], as runs that lie
    /// together.
    pub(super) fn numbered(&self, range: Range<usize>) -> impl Iterator<Item = Run<'_>> {
        let mut end = 0;
        self.parts
            .iter()
            .map(|part| (part.draws(), Some(part)))
            .chain(std::iter::once((&self.draws[..], None)))
            .filter_map(move |(draws, part)| {
                let start = end;
                end += draws.len();
                let (from, to) = (range.start.max(start), range.end.min(end));
                (from < to).then(|| Run {
                    first: from,
                    draws: &draws[from - start..to - start],
                    part: part.map(|part| (part, from - start)),
                })
            })
    }

    /// The draw of `number`.
    pub(super) fn numbered_one(&self, number: usize) -> Option<&Draw> {
        self.numbered(number..number + 1).next()?.draws.first()
    }

    /// The point lights, in the order they were recorded.
    #[must_use]
    pub fn lights(&self) -> &[PointLight] {
        &self.lights
    }

    /// What happens to the drawn pixels on their way out.
    #[must_use]
    pub const fn finish(&self) -> &Finish {
        &self.finish
    }

    /// Draws it has room for.
    #[cfg(test)]
    pub(super) const fn draws_capacity(&self) -> usize {
        self.draws.capacity()
    }

    /// Empty it, keeping its allocations.
    fn reset(&mut self, cells: Size, pixels: Size, view: Option<&View>, environment: Environment) {
        self.parts.clear();
        self.draws.clear();
        self.lights.clear();
        self.cells = cells;
        self.pixels = pixels;
        self.view = view.copied();
        self.environment = environment;
        let mut effects = std::mem::take(&mut self.finish.effects);
        effects.clear();
        self.finish = Finish {
            effects,
            ..Finish::default()
        };
    }
}

/// Records frames into [`SceneList`]s, with [`Rasterizer`](super::Rasterizer)'s methods less the
/// frame, the view and the environment.
///
/// Caller-owned and reused: a list no backend holds any more is recorded into again, so a steady
/// state allocates nothing.
///
/// ```
/// use bmux_color::Rgb;
/// use bmux_tui::geometry::Size;
/// use bmux_tui_components::raster3d::{
///     CellOptions, CpuBackend, Environment, Instance, Mesh, MeshRef, Recorder, RenderBackend,
///     RenderSpec, View,
/// };
/// use bmux_tui_components::world::{Camera, Vec3};
///
/// let cube = Mesh::cuboid(Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0), Rgb::WHITE);
/// let cube = MeshRef::new(cube);
/// let camera = Camera::new(Vec3::new(4.0, 3.0, 6.0), Vec3::ZERO);
/// let view = View::new(&camera, Size::new(40, 12), 2.0).expect("a view");
///
/// let mut recorder = Recorder::new();
/// let mut backend = CpuBackend::new();
/// recorder.begin(&view, &Environment::DEFAULT);
/// recorder.draw(&cube, &Instance::IDENTITY);
/// let spec = RenderSpec::new().cells(CellOptions::default());
/// let drawn = backend.render(&recorder.finish(), &spec)?;
/// let cells = drawn.cells().expect("asked for");
/// assert_eq!(cells.size(), Size::new(40, 12));
/// // Then, in a paint: cells.paint(cx, 0, 0);
/// # Ok::<(), bmux_tui_components::raster3d::RenderError>(())
/// ```
#[derive(Debug, Default)]
pub struct Recorder {
    scene: Arc<SceneList>,
    /// Lists recorded before. A backend may still hold them.
    spare: Vec<Arc<SceneList>>,
    /// Draws each list has room for from the start.
    capacity: usize,
}

/// The most lists a [`Recorder`] keeps besides the one it records: two views a frame, each with
/// frames in flight.
const SPARE_SCENES: usize = 8;

impl Recorder {
    /// A recorder of nothing yet: [`Self::begin`] a frame first.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A recorder whose lists have room for `draws` draws from the start, so that none grows in
    /// the middle of an animation until it has more.
    #[must_use]
    pub fn with_capacity(draws: usize) -> Self {
        Self {
            capacity: draws,
            ..Self::default()
        }
    }

    /// Start a frame seen through `view`, forgetting what was recorded.
    pub fn begin(&mut self, view: &View, environment: &Environment) {
        self.start(view.cells(), view.pixels(), Some(view), environment);
    }

    /// Start a frame that shows only its background, `cells` large at `density` pixels per cell:
    /// for a camera without a view ([`View::with_density`] gave `None`). Draws into it are
    /// dropped.
    pub fn begin_blank(&mut self, cells: Size, density: [u16; 2], environment: &Environment) {
        let pixels = Size::new(
            cells.width.saturating_mul(density[0]),
            cells.height.saturating_mul(density[1]),
        );
        self.start(cells, pixels, None, environment);
    }

    fn start(&mut self, cells: Size, pixels: Size, view: Option<&View>, environment: &Environment) {
        // Lists let go since: they drop their meshes and textures now, so a texture changed for
        // the next frame is not copied for a list nobody will draw.
        let mut free = None;
        for (index, spare) in self.spare.iter_mut().enumerate() {
            if let Some(scene) = Arc::get_mut(spare) {
                scene.parts.clear();
                scene.draws.clear();
                scene.finish.effects.clear();
                free = Some(index);
            }
        }
        if Arc::get_mut(&mut self.scene).is_none() {
            let next = free.map_or_else(Arc::default, |index| self.spare.swap_remove(index));
            let last = std::mem::replace(&mut self.scene, next);
            if self.spare.len() < SPARE_SCENES {
                self.spare.push(last);
            }
        }
        let capacity = self.capacity;
        let scene = self.scene_mut();
        scene.reset(cells, pixels, view, *environment);
        scene.draws.reserve(capacity);
    }

    /// The list being recorded, a copy of its own if [`Self::finish`] gave it away.
    fn scene_mut(&mut self) -> &mut SceneList {
        Arc::make_mut(&mut self.scene)
    }

    fn push(&mut self, draw: Draw) {
        if self.scene.view.is_some() {
            self.scene_mut().draws.push(draw);
        }
    }

    fn extend(&mut self, draws: impl Iterator<Item = Draw>) {
        if self.scene.view.is_some() {
            self.scene_mut().draws.extend(draws);
        }
    }

    draws!();

    /// Record everything of `part`. Parts are drawn before the frame's other draws, in the
    /// order they are recorded in, so that of two surfaces at one depth the part's stays.
    pub fn part(&mut self, part: &Part) {
        if self.scene.view.is_some() {
            self.scene_mut().parts.push(part.clone());
        }
    }

    /// Add `lights` to the frame's (see [`Rasterizer::light`](super::Rasterizer::light)). They
    /// light everything recorded, before or after: a frame has one set of lights.
    pub fn light(&mut self, lights: &[PointLight]) {
        self.scene_mut().lights.extend_from_slice(lights);
    }

    /// Show `background` where nothing is drawn, instead of the environment's sky.
    pub fn background(&mut self, background: Background) {
        self.scene_mut().finish.background = background;
    }

    /// Change every shown pixel by `effect`, after the effects recorded before it.
    pub fn effect(&mut self, effect: &Effect) {
        self.scene_mut().finish.effects.push(effect.clone());
    }

    /// Forget the effects recorded so far.
    pub fn clear_effects(&mut self) {
        self.scene_mut().finish.effects.clear();
    }

    /// Streak the edges of the view with `lines`.
    pub fn speed_lines(&mut self, lines: Option<SpeedLines>) {
        self.scene_mut().finish.speed_lines = lines;
    }

    /// Pass every shown colour through `grade`, after everything else.
    pub fn grade(&mut self, grade: Option<ColorGrade>) {
        self.scene_mut().finish.grade = grade;
    }

    /// Start a frame that shows what `scene` does through `view`, which may be of another
    /// density: the same draws, lights and finish. Without a view it is `scene`'s size at
    /// `density` pixels per cell, and only its background shows.
    pub fn begin_again(&mut self, scene: &SceneList, view: Option<&View>, density: [u16; 2]) {
        match view {
            Some(view) => self.begin(view, &scene.environment),
            None => self.begin_blank(scene.cells, density, &scene.environment),
        }
        let own = self.scene_mut();
        if view.is_some() {
            own.parts.extend_from_slice(&scene.parts);
            own.draws.extend_from_slice(&scene.draws);
        }
        own.lights.extend_from_slice(&scene.lights);
        own.finish.clone_from(&scene.finish);
    }

    /// The frame, for [`RenderBackend::submit`](super::RenderBackend::submit). Recording may go
    /// on: what was given away does not change.
    #[must_use]
    pub fn finish(&self) -> Arc<SceneList> {
        Arc::clone(&self.scene)
    }
}
