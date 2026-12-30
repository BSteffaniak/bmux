//! Shaders over the composition, and the parts of it that they read by themselves.

use std::sync::Arc;

use bmux_gpu::GpuContext;
use bmux_render_shaders::{FrameUniforms, InputSource, Layer, ParameterValues, ThemeUniforms};
use bmux_shader_graph::{Chain, Effect, Frame, Graph, Program, Rect, Region, Shown, Target};

/// One shader over a target.
#[derive(Clone, Debug, PartialEq)]
pub struct ShaderEffect {
    /// Its number in the target: what the shader keeps from frame to frame follows it.
    pub id: u64,
    pub program: Arc<Program>,
    pub values: Arc<ParameterValues>,
    pub uniforms: FrameUniforms,
    /// Draws glow and the like at half their resolution.
    pub lighter: bool,
}

/// The shaders over one target, in the order they are drawn.
#[derive(Clone, Debug, PartialEq)]
pub struct ShaderChain {
    pub target: Target,
    pub effects: Vec<ShaderEffect>,
}

/// Everything shaders draw over the output. Rectangles are pixels of the window: left, top,
/// width and height.
#[derive(Clone, Debug, PartialEq)]
pub struct ShaderScene {
    pub chains: Vec<ShaderChain>,
    pub theme: ThemeUniforms,
    /// Where programs draw; the rest is decoration.
    pub content: Vec<[f32; 4]>,
    /// What is selected.
    pub selection: Vec<[f32; 4]>,
}

impl ShaderScene {
    /// The parts of the composition that a pass reads which runs with the values it has.
    fn layers(&self) -> Vec<Layer> {
        let mut layers: Vec<Layer> = self
            .chains
            .iter()
            .flat_map(|chain| &chain.effects)
            .flat_map(|effect| {
                let passes = &effect.program.package().manifest.passes;
                passes.iter().filter(|pass| pass.when.holds(&effect.values))
            })
            .flat_map(|pass| &pass.inputs)
            .filter_map(|input| match input.source {
                InputSource::Layer(layer) if layer != Layer::Composition => Some(layer),
                _ => None,
            })
            .collect();
        layers.sort_unstable();
        layers.dedup();
        layers
    }
}

/// Where a run of a layer's quads is drawn from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LayerRun {
    /// Quads that replace what is there, by nothing.
    Erase,
    Atlas,
    Picture(usize),
}

/// The quads of one layer, and the texture that keeps them.
pub(crate) struct LayerQuads<Q> {
    pub layer: Layer,
    pub quads: Vec<Q>,
    /// Where each run starts.
    pub runs: Vec<(usize, LayerRun)>,
    pub texture: wgpu::Texture,
    pub drawn: bool,
}

impl<Q> LayerQuads<Q> {
    pub fn push(&mut self, run: LayerRun, quad: Q) {
        if self.runs.last().is_none_or(|(_, last)| *last != run) {
            self.runs.push((self.quads.len(), run));
        }
        self.quads.push(quad);
    }

    /// Whether quads drawn as `part` belong to it.
    pub fn takes(&self, part: Layer) -> bool {
        self.layer == part
            // All that is written, until the programs' share is taken out of it.
            || (self.layer == Layer::Decorations
                && matches!(part, Layer::Background | Layer::Text))
    }

    /// Each run with its quads, numbered from `base`.
    #[allow(clippy::cast_possible_truncation)] // Bounded by the renderer's quad budget.
    pub fn ranges(
        &self,
        base: usize,
    ) -> impl Iterator<Item = (std::ops::Range<u32>, LayerRun)> + '_ {
        self.runs
            .iter()
            .enumerate()
            .map(move |(index, (start, run))| {
                let end = self
                    .runs
                    .get(index + 1)
                    .map_or(self.quads.len(), |(next, _)| *next);
                ((base + start) as u32..(base + end) as u32, *run)
            })
    }
}

/// What the window's shaders take on its device. `Q` is a quad of the renderer.
pub(crate) struct Shaders<Q> {
    pub graph: Graph,
    pub scene: ShaderScene,
    pub layers: Vec<LayerQuads<Q>>,
    /// The scene changed since it was last drawn.
    pub moved: bool,
    /// What of the composition this frame changed.
    pub damage: Region,
    /// What shows the last result, and which that was.
    pub shown: Option<(wgpu::Texture, wgpu::BindGroup)>,
}

impl<Q> Shaders<Q> {
    pub fn new(context: &GpuContext, scene: ShaderScene) -> Self {
        Self {
            graph: Graph::new(context),
            scene,
            layers: Vec::new(),
            moved: true,
            damage: Region::default(),
            shown: None,
        }
    }

    /// Keeps the layers the scene reads, each made by `texture` when it is new. Says whether
    /// there is a new one, which has nothing in it yet.
    pub fn fit_layers(&mut self, texture: impl Fn(Layer) -> wgpu::Texture) -> bool {
        let wanted = self.scene.layers();
        self.layers.retain(|held| wanted.contains(&held.layer));
        let before = self.layers.len();
        for layer in wanted {
            if !self.layers.iter().any(|held| held.layer == layer) {
                self.layers.push(LayerQuads {
                    layer,
                    quads: Vec::new(),
                    runs: Vec::new(),
                    texture: texture(layer),
                    drawn: false,
                });
            }
        }
        self.layers.len() > before
    }

    /// Records drawing the scene over `composition`.
    pub fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        composition: &wgpu::Texture,
    ) -> Option<Shown> {
        let chains: Vec<Chain<'_>> = self
            .scene
            .chains
            .iter()
            .map(|chain| Chain {
                target: chain.target.clone(),
                effects: chain
                    .effects
                    .iter()
                    .map(|effect| Effect {
                        id: effect.id,
                        program: &effect.program,
                        values: &effect.values,
                        uniforms: &effect.uniforms,
                        lighter: effect.lighter,
                    })
                    .collect(),
            })
            .collect();
        let layers: Vec<(Layer, &wgpu::Texture)> = self
            .layers
            .iter()
            .map(|held| (held.layer, &held.texture))
            .collect();
        self.graph.encode(
            encoder,
            &Frame {
                composition,
                layers: &layers,
                theme: &self.scene.theme,
                chains: &chains,
                damage: &self.damage,
            },
        )
    }
}

/// The pixels a rectangle touches.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped to 0; `as` saturates.
pub(crate) fn touched([x, y, width, height]: [f32; 4]) -> Rect {
    let (left, top) = (x.max(0.0).floor() as u32, y.max(0.0).floor() as u32);
    let (right, bottom) = (
        (x + width).max(0.0).ceil() as u32,
        (y + height).max(0.0).ceil() as u32,
    );
    Rect::new(
        left,
        top,
        right.saturating_sub(left),
        bottom.saturating_sub(top),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rectangle_touches_every_pixel_it_covers_in_part() {
        assert_eq!(touched([1.5, 2.0, 1.0, 3.2]), Rect::new(1, 2, 2, 4));
        assert_eq!(touched([-4.0, 0.0, 2.0, 1.0]), Rect::new(0, 0, 0, 1));
    }
}
