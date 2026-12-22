//! A frame's draws recorded instead of drawn: the [`SceneList`] a
//! [`RenderBackend`](super::RenderBackend) draws, and the [`Recorder`] that fills it.

use std::sync::Arc;

use bmux_tui::geometry::Size;

use super::asset::{MeshRef, TextureRef};
use super::effects::{PointLight, Sprite, Streak};
use super::finish::{Background, ColorGrade, Finish, SpeedLines};
use super::raster::Instance;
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

/// Everything one frame is drawn from: plain data that borrows nothing, so a backend can draw
/// it on another thread, after the caller moved on, or a second time elsewhere.
///
/// What it means is what [`Rasterizer`](super::Rasterizer) does with the same calls:
///
/// 1. every pixel starts as the environment's sky, nothing drawn there;
/// 2. the draws, in order: a pixel is written when strictly nearer than what it holds, so of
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

    /// The draws, in the order they were recorded.
    #[must_use]
    pub fn draws(&self) -> &[Draw] {
        &self.draws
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
        self.draws.clear();
        self.lights.clear();
        self.cells = cells;
        self.pixels = pixels;
        self.view = view.copied();
        self.environment = environment;
        self.finish = Finish::default();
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
/// a frame in flight.
const SPARE_SCENES: usize = 4;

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
                scene.draws.clear();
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

    /// Record `mesh` through `instance` (see [`Rasterizer::draw`](super::Rasterizer::draw)).
    pub fn draw(&mut self, mesh: &MeshRef, instance: &Instance) {
        self.draw_dithered(mesh, instance, 1.0);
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

    /// Add `lights` to the frame's (see [`Rasterizer::light`](super::Rasterizer::light)). They
    /// light everything recorded, before or after: a frame has one set of lights.
    pub fn light(&mut self, lights: &[PointLight]) {
        self.scene_mut().lights.extend_from_slice(lights);
    }

    /// Show `background` where nothing is drawn, instead of the environment's sky.
    pub fn background(&mut self, background: Background) {
        self.scene_mut().finish.background = background;
    }

    /// Streak the edges of the view with `lines`.
    pub fn speed_lines(&mut self, lines: Option<SpeedLines>) {
        self.scene_mut().finish.speed_lines = lines;
    }

    /// Pass every shown colour through `grade`, after everything else.
    pub fn grade(&mut self, grade: Option<ColorGrade>) {
        self.scene_mut().finish.grade = grade;
    }

    /// The frame, for [`RenderBackend::submit`](super::RenderBackend::submit). Recording may go
    /// on: what was given away does not change.
    #[must_use]
    pub fn finish(&self) -> Arc<SceneList> {
        Arc::clone(&self.scene)
    }
}
