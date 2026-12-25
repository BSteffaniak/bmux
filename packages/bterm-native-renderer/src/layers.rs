//! GPU layers ([`bmux_tui::gpu_layer`]): pictures others finished on this renderer's own GPU
//! context, sampled where they are. One that cannot be drawn is left to its fallback, the image
//! of the same key or the cells below.

use bmux_gpu::{GpuContext, SharedTexture, wgpu};
use bmux_tui::geometry::Rect;
use bmux_tui::gpu_layer::{GpuContextToken, PreparedLayer};
use bmux_tui::image::ImageKey;
use bmux_tui::presentation::PreparedPresentation;

use crate::RenderError;
use crate::gpu::Gpu;

/// Layers drawn in one frame; the rest are left to their fallbacks.
const MAX_LAYERS: usize = 256;
/// Rectangles the layers of one frame may show in.
const MAX_RUNS: usize = 16_384;

/// Names `context` to those who prepare frames for this renderer; `None` once it is lost.
pub(crate) fn token(context: &GpuContext) -> Option<GpuContextToken> {
    (!context.is_lost()).then(|| GpuContextToken::new(context.id().get()))
}

/// One layer of the frame, ready to be drawn.
pub(crate) struct LayerDraw {
    pub(crate) key: ImageKey,
    pub(crate) image_boundary: usize,
    pub(crate) native_boundary: usize,
    pub(crate) bind: usize,
    /// All of it, in frame pixels.
    pub(crate) rect: [f32; 4],
    /// Where it shows.
    pub(crate) runs: Vec<[f32; 4]>,
}

/// The texture `layer` brought, if it can be sampled on `context`.
///
/// The source is cast only once the tokens say that it is of this build and this context. Then
/// a cast is merely checked, never trusted: a source of another type is not drawn.
fn texture<'a>(layer: &'a PreparedLayer, context: &GpuContext) -> Option<&'a SharedTexture> {
    if token(context) != Some(layer.context()) {
        return None;
    }
    let shared = layer.source().downcast_ref::<SharedTexture>()?;
    let texture = &shared.texture;
    let filterable = matches!(
        texture.format().sample_type(None, None),
        Some(wgpu::TextureSampleType::Float { filterable: true })
    );
    (shared.context == context.id()
        && filterable
        && texture.dimension() == wgpu::TextureDimension::D2
        && texture.sample_count() == 1
        && texture
            .usage()
            .contains(wgpu::TextureUsages::TEXTURE_BINDING))
    .then_some(shared)
}

/// The layers of `prepared` that are drawn, in drawing order.
pub(crate) fn prepare(
    gpu: &mut Gpu,
    prepared: &PreparedPresentation,
    cell: [f32; 2],
) -> Result<Vec<LayerDraw>, RenderError> {
    let mut draws = Vec::new();
    let mut runs = 0;
    for layer in prepared.gpu_layers() {
        let Some(shared) = texture(layer, gpu.context()) else {
            continue;
        };
        let bounds = layer.bounds();
        // Retained local grids are drawn over the root's cells, and no image overlaps them.
        let covered = prepared
            .grid_fragments()
            .iter()
            .flat_map(|fragment| fragment.visible_clips())
            .any(|clip| overlaps(layer, *clip));
        runs += layer.visible().len();
        if covered || bounds.width == 0 || bounds.height == 0 {
            continue;
        }
        if draws.len() == MAX_LAYERS || runs > MAX_RUNS {
            break;
        }
        // Cells of a screen, exact in `f32`; what lies far off it is clipped away.
        #[allow(clippy::cast_precision_loss)]
        let rect = [
            bounds.x as f32 * cell[0],
            bounds.y as f32 * cell[1],
            f32::from(bounds.width) * cell[0],
            f32::from(bounds.height) * cell[1],
        ];
        draws.push(LayerDraw {
            key: layer.key().clone(),
            image_boundary: layer.image_boundary(),
            native_boundary: layer.native_boundary(),
            bind: gpu.layer_draw(shared, layer.source(), rect)?,
            rect,
            runs: pixels(layer, cell).collect(),
        });
    }
    Ok(draws)
}

fn overlaps(layer: &PreparedLayer, area: Rect) -> bool {
    layer
        .visible()
        .iter()
        .any(|shown| !shown.intersection(area).is_empty())
}

/// Where `layer` shows, in frame pixels.
fn pixels(layer: &PreparedLayer, cell: [f32; 2]) -> impl Iterator<Item = [f32; 4]> {
    layer.visible().iter().map(move |area| {
        [
            f32::from(area.x) * cell[0],
            f32::from(area.y) * cell[1],
            f32::from(area.width) * cell[0],
            f32::from(area.height) * cell[1],
        ]
    })
}

/// Frame pixels to draw again between the layers `old` and `next`: where each showed that is
/// not drawn just the same now, and where each shows that was not.
pub(crate) fn damage(
    old: &[PreparedLayer],
    next: &[PreparedLayer],
    cell: [f32; 2],
) -> Vec<[f32; 4]> {
    let same = |layer: &PreparedLayer, others: &[PreparedLayer]| {
        others.iter().any(|other| layer.same_draw(other))
    };
    let gone = old.iter().filter(|layer| !same(layer, next));
    let new = next.iter().filter(|layer| !same(layer, old));
    gone.chain(new)
        .flat_map(|layer| pixels(layer, cell))
        .collect()
}

/// Frames a texture's bind group is kept without being drawn: a producer draws into a few
/// textures in turn.
const KEPT_FRAMES: u64 = 8;

/// The bind groups sampling layers' textures, kept from frame to frame.
#[derive(Default)]
pub(crate) struct Binds {
    frame: u64,
    entries: Vec<(wgpu::TextureView, wgpu::BindGroup, u64)>,
}

impl Binds {
    /// A frame begins: forget what has not been drawn for a while.
    pub(crate) fn begin_frame(&mut self) {
        self.frame += 1;
        let frame = self.frame;
        self.entries
            .retain(|(.., used)| used + KEPT_FRAMES >= frame);
    }

    /// The bind group sampling `view`, and whether it was made now.
    pub(crate) fn get(
        &mut self,
        view: &wgpu::TextureView,
        make: impl FnOnce(&wgpu::TextureView) -> wgpu::BindGroup,
    ) -> (wgpu::BindGroup, bool) {
        let frame = self.frame;
        if let Some((_, bind, used)) = self.entries.iter_mut().find(|(known, ..)| known == view) {
            *used = frame;
            return (bind.clone(), false);
        }
        let bind = make(view);
        self.entries.push((view.clone(), bind.clone(), frame));
        (bind, true)
    }
}
