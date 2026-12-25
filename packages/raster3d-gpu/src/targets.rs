//! The textures a scene is drawn into.

use std::sync::Arc;

use bmux_gpu::wgpu;
use bmux_gpu::{ContextId, GpuContext, SharedTexture};
use bmux_tui::geometry::Size;
use wgpu::{TextureFormat, TextureUsages};

use crate::projection::DepthScale;

/// A texture and a view of all of it.
#[derive(Debug, Clone)]
pub struct Layer {
    /// The texture.
    pub texture: wgpu::Texture,
    /// The view.
    pub view: wgpu::TextureView,
}

impl Layer {
    pub(crate) fn new(
        device: &wgpu::Device,
        label: &str,
        [width, height]: [u32; 2],
        format: TextureFormat,
        usage: TextureUsages,
    ) -> Self {
        Self::viewed(device, label, [width, height], format, usage, &[])
    }

    /// A layer that may also be viewed as `views`.
    fn viewed(
        device: &wgpu::Device,
        label: &str,
        [width, height]: [u32; 2],
        format: TextureFormat,
        usage: TextureUsages,
        views: &[TextureFormat],
    ) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: usage | TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_SRC,
            view_formats: views,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self { texture, view }
    }
}

/// Which finished colours a frame needs, beside its depths and tags. Each asked for is one pass
/// over the frame, unless the scene has nothing to do in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Wanted {
    /// The scene with its lights and fog: what a
    /// [`FrameBuffer`](bmux_tui_components::raster3d::FrameBuffer) holds.
    pub scene: bool,
    /// That with its [`Finish`](bmux_tui_components::raster3d::Finish): what cells and images
    /// are made of.
    pub shown: bool,
}

/// Where a scene is drawn, and what was drawn there: textures of one texel per sample, which
/// later passes may bind (`TEXTURE_BINDING`) or copy from (`COPY_SRC`).
///
/// They are kept from frame to frame and made again when the size changes. Drawing into them
/// again overwrites them on the GPU in the order of submission, but for a picture handed out
/// with [`Self::share`], which stays as it is for as long as someone holds it.
#[derive(Debug)]
pub struct SceneTargets {
    context: ContextId,
    samples: [u16; 2],
    size: [u32; 2],
    layers: Option<Layers>,
    /// Which layer holds the last frame's colours.
    pub(crate) scene_at: Option<Colors>,
    pub(crate) shown_at: Option<Colors>,
    pub(crate) depth_scale: DepthScale,
    generation: u64,
    /// Whether the device views `Rgba8Unorm` textures as sRGB ones.
    srgb_views: bool,
    /// Pictures handed out: drawn into again once nobody else holds them.
    lent: Vec<Lent>,
}

/// The most pictures handed out that are kept to be drawn into again.
const MAX_LENT: usize = 4;

/// A finished picture handed out, and which layer it was.
#[derive(Debug)]
struct Lent {
    at: Colors,
    layer: Layer,
    shared: Arc<SharedTexture>,
}

impl Lent {
    fn free(&mut self) -> bool {
        Arc::get_mut(&mut self.shared).is_some()
    }
}

/// Before `layer`, the one `at`, is drawn into: if it was handed out and is still held, put a
/// returned one or a new one in its place.
fn keep_lent(lent: &mut [Lent], at: Colors, layer: &mut Layer, make: impl FnOnce() -> Layer) {
    let mut lent: Vec<_> = lent.iter_mut().filter(|lent| lent.at == at).collect();
    let held = lent
        .iter_mut()
        .find(|lent| lent.layer.texture == layer.texture)
        .is_some_and(|lent| !lent.free());
    if held {
        *layer = lent
            .into_iter()
            .find_map(|lent| lent.free().then(|| lent.layer.clone()))
            .unwrap_or_else(make);
    }
}

/// Which texture holds a finished colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Colors {
    /// The one the draws went into: nothing was left to do.
    Drawn,
    Scene,
    Shown,
}

#[derive(Debug)]
pub struct Layers {
    pub drawn: Layer,
    pub depth: Layer,
    pub tags: Layer,
    pub scene: Option<Layer>,
    pub shown: Option<Layer>,
}

impl SceneTargets {
    /// Targets with one sample per pixel. Nothing is made until something is drawn.
    #[must_use]
    pub fn new(context: &GpuContext) -> Self {
        Self::with_samples(context, [1, 1])
    }

    /// Targets with `samples` samples per pixel of the scene's view, across and down (at least
    /// `1`), for a later pass to average.
    ///
    /// Everything keeps its size in pixels, so the scene is the same one, only finer: a sprite
    /// that covers one pixel covers all its samples. The screen door of dithered draws is one
    /// sample fine, so averaging makes it a transparency; the sky's rows and its stars
    /// are those of the pixel.
    #[must_use]
    pub fn with_samples(context: &GpuContext, samples: [u16; 2]) -> Self {
        Self {
            context: context.id(),
            samples: samples.map(|samples| samples.max(1)),
            size: [0; 2],
            layers: None,
            scene_at: None,
            shown_at: None,
            depth_scale: DepthScale::default(),
            generation: 0,
            srgb_views: context
                .adapter()
                .get_downlevel_capabilities()
                .flags
                .contains(wgpu::DownlevelFlags::VIEW_FORMATS),
            lent: Vec::new(),
        }
    }

    /// The context they belong to.
    #[must_use]
    pub const fn context(&self) -> ContextId {
        self.context
    }

    /// Samples per pixel, across and down.
    #[must_use]
    pub const fn samples(&self) -> [u16; 2] {
        self.samples
    }

    /// Samples across and down.
    #[must_use]
    pub const fn size(&self) -> [u32; 2] {
        self.size
    }

    /// The drawn scene with its lights and fog (`Rgba8Unorm`, opaque), if the last frame was
    /// asked for it.
    #[must_use]
    pub fn scene(&self) -> Option<&Layer> {
        self.layer(self.scene_at?)
    }

    /// The finished picture (`Rgba8Unorm`, opaque), if the last frame was asked for it.
    #[must_use]
    pub fn shown(&self) -> Option<&Layer> {
        self.layer(self.shown_at?)
    }

    /// [`Self::shown`] for another renderer on this context to sample, through a view that
    /// decodes sRGB. Nothing is drawn into it while the result is held; its holder lets go once the
    /// GPU has finished what samples it. `None` also on a device without such views (OpenGL).
    #[must_use]
    pub fn share(&mut self) -> Option<Arc<SharedTexture>> {
        if !self.srgb_views {
            return None;
        }
        let at = self.shown_at?;
        let layer = self.shown()?.clone();
        let known = self
            .lent
            .iter_mut()
            .find(|lent| lent.layer.texture == layer.texture);
        if let Some(lent) = known {
            // It was free when this frame was drawn, unless this frame was shared already.
            if let Some(shared) = Arc::get_mut(&mut lent.shared) {
                shared.generation = self.generation;
            }
            return Some(Arc::clone(&lent.shared));
        }
        let view = layer.texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("raster3d shared"),
            format: Some(TextureFormat::Rgba8UnormSrgb),
            // An sRGB view cannot be written as storage, which the texture can.
            usage: Some(TextureUsages::TEXTURE_BINDING),
            ..Default::default()
        });
        let shared = Arc::new(SharedTexture {
            texture: layer.texture.clone(),
            view,
            generation: self.generation,
            context: self.context,
        });
        if self.lent.len() == MAX_LENT {
            self.lent.remove(0);
        }
        self.lent.push(Lent {
            at,
            layer,
            shared: Arc::clone(&shared),
        });
        Some(shared)
    }

    /// The depths (`Depth32Float`): see [`Self::depth_scale`].
    #[must_use]
    pub fn depth(&self) -> Option<&Layer> {
        self.layers.as_ref().map(|layers| &layers.depth)
    }

    /// The tag of the draw that shows at each sample (`R32Uint`), `0` for meshes and the sky.
    #[must_use]
    pub fn tags(&self) -> Option<&Layer> {
        self.layers.as_ref().map(|layers| &layers.tags)
    }

    /// What makes `1 / z` of the last frame's depths.
    #[must_use]
    pub const fn depth_scale(&self) -> DepthScale {
        self.depth_scale
    }

    /// Changes with every frame drawn into them.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    fn layer(&self, at: Colors) -> Option<&Layer> {
        let layers = self.layers.as_ref()?;
        match at {
            Colors::Drawn => Some(&layers.drawn),
            Colors::Scene => layers.scene.as_ref(),
            Colors::Shown => layers.shown.as_ref(),
        }
    }

    /// Make them fit a view of `pixels`, with the finished layers asked for.
    pub(crate) fn fit(
        &mut self,
        device: &wgpu::Device,
        pixels: Size,
        scene: bool,
        shown: bool,
    ) -> Result<&Layers, String> {
        let size = [
            u32::from(pixels.width) * u32::from(self.samples[0]),
            u32::from(pixels.height) * u32::from(self.samples[1]),
        ];
        if size.contains(&0) {
            return Err("a view of no pixels".to_owned());
        }
        let most = device.limits().max_texture_dimension_2d;
        if size[0].max(size[1]) > most {
            return Err(format!("{} x {} samples", size[0], size[1]));
        }
        if size != self.size {
            self.layers = None;
            self.lent.clear();
            self.size = size;
        }
        self.scene_at = None;
        self.shown_at = None;
        self.generation += 1;
        let views: &[_] = if self.srgb_views {
            &[TextureFormat::Rgba8UnormSrgb]
        } else {
            &[]
        };
        let color = |label, usage| {
            Layer::viewed(device, label, size, TextureFormat::Rgba8Unorm, usage, views)
        };
        let attachment = TextureUsages::RENDER_ATTACHMENT;
        let draws = || color("raster3d colours", attachment);
        let layers = self.layers.get_or_insert_with(|| Layers {
            drawn: draws(),
            depth: Layer::new(
                device,
                "raster3d depths",
                size,
                TextureFormat::Depth32Float,
                attachment,
            ),
            tags: Layer::new(
                device,
                "raster3d tags",
                size,
                TextureFormat::R32Uint,
                attachment,
            ),
            scene: None,
            shown: None,
        });
        keep_lent(&mut self.lent, Colors::Drawn, &mut layers.drawn, draws);
        for (wanted, at, layer, label) in [
            (scene, Colors::Scene, &mut layers.scene, "raster3d scene"),
            (shown, Colors::Shown, &mut layers.shown, "raster3d shown"),
        ] {
            if wanted {
                let make = || color(label, TextureUsages::STORAGE_BINDING);
                keep_lent(&mut self.lent, at, layer.get_or_insert_with(make), make);
            }
        }
        Ok(layers)
    }
}
