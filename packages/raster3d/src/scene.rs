//! What a view is told to show.

use bmux_tui_components::raster3d::{
    Background, ColorGrade, Effect, Instance, MeshRef, Part, PointLight, Recorder, SpeedLines,
    Sprite, Streak, TextureMaterial, TextureRef, TexturedQuad, View,
};

/// One frame of a view, being described.
///
/// Of two surfaces at the same depth the one recorded first shows, and everything in a
/// [`Part`] counts as recorded before everything else.
#[derive(Debug)]
pub struct Scene<'r> {
    pub(crate) recorder: &'r mut Recorder,
    pub(crate) view: Option<View>,
}

impl Scene<'_> {
    /// Where the scene is seen from, to leave out what cannot be seen
    /// ([`View::sphere_visible`]) or to find where something shows ([`View::project`]). `None`
    /// for a camera that sees nothing: only the background shows.
    ///
    /// Its pixels are those of half blocks; what is shown may be finer.
    #[must_use]
    pub const fn view(&self) -> Option<&View> {
        self.view.as_ref()
    }

    /// Draw `mesh` through `instance`.
    pub fn draw(&mut self, mesh: &MeshRef, instance: &Instance) {
        self.recorder.draw(mesh, instance);
    }

    /// Draw `mesh` once through each of `instances`: as as many [`Self::draw`]s, but cheaper.
    pub fn draw_many(&mut self, mesh: &MeshRef, instances: impl IntoIterator<Item = Instance>) {
        self.recorder.draw_many(mesh, instances);
    }

    /// Draw `mesh` through `instance`, keeping `coverage` of its pixels: a screen door.
    pub fn draw_dithered(&mut self, mesh: &MeshRef, instance: &Instance, coverage: f64) {
        self.recorder.draw_dithered(mesh, instance, coverage);
    }

    /// Draw `texture` on `quad`, tagged `tag`.
    pub fn draw_textured(
        &mut self,
        quad: &TexturedQuad,
        texture: &TextureRef,
        material: &TextureMaterial,
        tag: u32,
    ) {
        self.recorder.draw_textured(quad, texture, material, tag);
    }

    /// Draw `sprite`.
    pub fn draw_sprite(&mut self, sprite: &Sprite) {
        self.recorder.draw_sprite(sprite);
    }

    /// Draw `streak`.
    pub fn draw_streak(&mut self, streak: &Streak) {
        self.recorder.draw_streak(streak);
    }

    /// Draw everything of `part`, which stays from frame to frame.
    pub fn part(&mut self, part: &Part) {
        self.recorder.part(part);
    }

    /// Light everything, drawn before or after, with `lights` too.
    pub fn light(&mut self, lights: &[PointLight]) {
        self.recorder.light(lights);
    }

    /// Show `background` where nothing is drawn, instead of the environment's sky.
    pub fn background(&mut self, background: Background) {
        self.recorder.background(background);
    }

    /// Change every pixel by `effect`, after the effects added before it.
    pub fn effect(&mut self, effect: &Effect) {
        self.recorder.effect(effect);
    }

    /// Streak the edges of the view with `lines`.
    pub fn speed_lines(&mut self, lines: Option<SpeedLines>) {
        self.recorder.speed_lines(lines);
    }

    /// Pass every colour through `grade`, after everything else.
    pub fn grade(&mut self, grade: Option<ColorGrade>) {
        self.recorder.grade(grade);
    }
}
