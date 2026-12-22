//! The textures a scene is drawn into.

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
            view_formats: &[],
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
/// again overwrites them on the GPU in the order of submission: give a presenter that still
/// shows the last frame targets of its own.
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

    /// [`Self::shown`] for another renderer on this context to draw.
    #[must_use]
    pub fn shared(&self) -> Option<SharedTexture> {
        self.shown().map(|layer| SharedTexture {
            texture: layer.texture.clone(),
            view: layer.view.clone(),
            generation: self.generation,
            context: self.context,
        })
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
            self.size = size;
        }
        self.scene_at = None;
        self.shown_at = None;
        self.generation += 1;
        let color = TextureFormat::Rgba8Unorm;
        let drawn = TextureUsages::RENDER_ATTACHMENT;
        let layers = self.layers.get_or_insert_with(|| {
            let layer = |label, format| Layer::new(device, label, size, format, drawn);
            Layers {
                drawn: layer("raster3d colours", color),
                depth: layer("raster3d depths", TextureFormat::Depth32Float),
                tags: layer("raster3d tags", TextureFormat::R32Uint),
                scene: None,
                shown: None,
            }
        });
        for (wanted, layer, label) in [
            (scene, &mut layers.scene, "raster3d scene"),
            (shown, &mut layers.shown, "raster3d shown"),
        ] {
            if wanted && layer.is_none() {
                let written = TextureUsages::STORAGE_BINDING;
                *layer = Some(Layer::new(device, label, size, color, written));
            }
        }
        Ok(layers)
    }
}
