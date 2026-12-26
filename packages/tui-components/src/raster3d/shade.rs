//! Effects: a program's own look for a drawn scene, given pixel by pixel.

use std::fmt;
use std::sync::Arc;

use bmux_color::Rgb;

use super::frame::{FrameBuffer, pack, unpack};
use super::view::View;
use crate::world::Vec3;

/// A change of a scene's pixels after its lights and fog: haze of its own, a painted sky, rain.
///
/// It is any function of a [`Pixel`], called on whichever threads draw. Clones share it, so one
/// made at the start is recorded into every frame ([`Recorder::effect`](super::Recorder::effect));
/// one that depends on the frame is made anew with what it needs moved into it.
///
/// ```
/// use bmux_color::Rgb;
/// use bmux_tui_components::raster3d::Effect;
///
/// // Ground mist, thinner with height, and whatever sky was there.
/// let mist = Effect::pixel(|pixel| match pixel.world() {
///     Some(at) if at.y < 1.0 => Rgb::new(200, 205, 210),
///     _ => pixel.color,
/// });
/// ```
#[derive(Clone)]
pub struct Effect {
    rows: Arc<Rows>,
    /// Whether it reads the whole lit scene.
    reads_scene: bool,
    twin: Option<Arc<ShaderTwin>>,
}

/// What a GPU runs for an [`Effect`]: see [`Effect::wgsl`].
#[derive(Debug, Clone, PartialEq)]
pub struct ShaderTwin {
    /// The shader, with `$` before the names it defines.
    pub source: Arc<str>,
    /// What `$data(i)` gives it.
    pub data: Vec<[f32; 4]>,
}

/// Changes a row of pixels.
type Rows = dyn Fn(Row<'_>) + Send + Sync;

/// Neighbouring pixels of a row.
pub(super) struct Row<'r> {
    pub view: &'r View,
    /// Their row, and the first one's column.
    pub y: u16,
    pub x: u16,
    /// Packed: see [`pack`].
    pub colors: &'r mut [u32],
    /// `1 / z`, `0` where nothing was drawn.
    pub depths: &'r [f64],
    pub tags: &'r [u32],
    /// The whole scene, drawn and lit, for the effects that read it.
    pub scene: Option<&'r FrameBuffer>,
}

impl Effect {
    /// The effect that gives every pixel, the sky's too, the colour `shade` makes of it.
    #[must_use]
    pub fn pixel(shade: impl Fn(&Pixel<'_>) -> Rgb + Send + Sync + 'static) -> Self {
        Self {
            // The whole row in one call, so that `shade` is inlined into its loop.
            rows: Arc::new(move |row: Row<'_>| row.each(&shade)),
            reads_scene: false,
            twin: None,
        }
    }

    /// The effect that gives every pixel the colour `shade` makes of it and of the whole scene:
    /// a puddle showing what stands behind it, an outline, a glow.
    ///
    /// The scene is as it was drawn and lit, in fog, without its background and before any
    /// effect: `shade` may read its colours, depths and tags anywhere, in the pixel's
    /// coordinates. It costs one more pass over the frame than [`Self::pixel`].
    #[must_use]
    pub fn view(shade: impl Fn(&Pixel<'_>, &FrameBuffer) -> Rgb + Send + Sync + 'static) -> Self {
        Self {
            rows: Arc::new(move |row: Row<'_>| {
                if let Some(scene) = row.scene {
                    row.each(|pixel| shade(pixel, scene));
                }
            }),
            reads_scene: true,
            twin: None,
        }
    }

    /// Return this effect with the WGSL a GPU runs for it. Without, scenes with it are drawn on
    /// the CPU.
    ///
    /// `source` defines `fn $shade(pixel: Pixel) -> vec3<f32>`, the colour of a pixel in whole
    /// steps of 0 to 255 (it is rounded). Every other name it defines also starts with `$`, so
    /// effects do not mix theirs. It may use:
    ///
    /// ```wgsl
    /// struct Pixel {
    ///     at: vec2<u32>,      // its column and row, as `Pixel::x` and `y`
    ///     color: vec3<f32>,   // 0 to 255
    ///     depth: f32,         // 0 where nothing was drawn
    ///     tag: u32,
    ///     ray: vec3<f32>,     // `Pixel::ray`: eye() + ray * depth is the point of the world
    /// }
    /// fn eye() -> vec3<f32>
    /// fn view_size() -> vec2<u32>
    /// // Where the point eye() + offset of the world shows: the column, the row (whole numbers
    /// // are the pixels' edges, as for `Lens::project`) and the depth; nowhere if that is not
    /// // positive.
    /// fn seen(offset: vec3<f32>) -> vec3<f32>
    /// fn $data(index: u32) -> vec4<f32>             // what `data` holds
    /// // For `Effect::view`, and clamped to the frame:
    /// fn scene_color(at: vec2<u32>) -> vec3<f32>
    /// fn scene_depth(at: vec2<u32>) -> f32
    /// fn scene_tag(at: vec2<u32>) -> u32
    /// ```
    ///
    /// A GPU counts in `f32`. Give places in `data` as offsets from the eye, subtracted in `f64`
    /// first, and compare them with `ray * depth`: far from the world's middle, `eye()` is only
    /// good to a millimetre or so. Tell surfaces apart by their tags, not by equal depths. Bring
    /// what goes into `sin` near zero, as nothing is promised of it for large numbers.
    ///
    /// Keep `source` the same from frame to frame and put what changes into `data`: each source
    /// is compiled once. Before it is used, a small picture is drawn with it and with the Rust
    /// function; if they differ by more than rounding, the CPU goes on drawing and the report
    /// says so.
    #[must_use]
    pub fn wgsl(
        mut self,
        source: impl Into<Arc<str>>,
        data: impl IntoIterator<Item = [f32; 4]>,
    ) -> Self {
        self.twin = Some(Arc::new(ShaderTwin {
            source: source.into(),
            data: data.into_iter().collect(),
        }));
        self
    }

    /// What a GPU runs for it, if there is something.
    #[must_use]
    pub fn twin(&self) -> Option<&ShaderTwin> {
        self.twin.as_deref()
    }

    /// Whether it reads the whole scene ([`Self::view`]).
    #[must_use]
    pub const fn reads_scene(&self) -> bool {
        self.reads_scene
    }

    /// Change `row`.
    pub(super) fn apply(&self, row: Row<'_>) {
        (self.rows)(row);
    }
}

impl Row<'_> {
    /// Give each pixel the colour `shade` makes of it.
    fn each(self, shade: impl Fn(&Pixel<'_>) -> Rgb) {
        let pixels = (self.x..).zip(self.colors).zip(self.depths).zip(self.tags);
        for (((x, color), &inverse), &tag) in pixels {
            *color = pack(shade(&Pixel {
                x,
                y: self.y,
                color: unpack(*color),
                depth: (inverse > 0.0).then_some(1.0 / inverse),
                tag,
                view: self.view,
            }));
        }
    }
}

impl fmt::Debug for Effect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Effect").finish_non_exhaustive()
    }
}

/// Whether they are clones of one effect.
impl PartialEq for Effect {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.rows, &other.rows)
    }
}

/// A pixel of a drawn scene, as an [`Effect`] gets it.
#[derive(Debug, Clone, Copy)]
pub struct Pixel<'v> {
    /// Its column in [`Self::view`].
    pub x: u16,
    /// Its row there, from the top.
    pub y: u16,
    /// What shows there so far: lit, in fog, the background where nothing was drawn, and
    /// changed by the effects before.
    pub color: Rgb,
    /// How far into the view what shows there is, or `None` where nothing was drawn.
    pub depth: Option<f64>,
    /// The tag of the draw that shows there ([`FrameBuffer::tag`](super::FrameBuffer::tag)).
    pub tag: u32,
    view: &'v View,
}

impl<'v> Pixel<'v> {
    /// The view it belongs to. With more than one sample per pixel it is the samples' view:
    /// an effect is asked for each of them.
    #[must_use]
    pub const fn view(&self) -> &'v View {
        self.view
    }

    /// Where the eye looks through it: a world vector as long as makes it reach a depth of `1`.
    #[must_use]
    pub fn ray(&self) -> Vec3 {
        let lens = self.view.lens();
        let right = (f64::from(self.x) + 0.5 - lens.cx) / lens.fx;
        let up = (lens.cy - f64::from(self.y) - 0.5) / lens.fy;
        let basis = &lens.basis;
        basis
            .forward
            .add_scaled(basis.right, right)
            .add_scaled(basis.up, up)
    }

    /// The point of the world that shows there, or `None` where nothing was drawn.
    #[must_use]
    pub fn world(&self) -> Option<Vec3> {
        let depth = self.depth?;
        Some(self.view.camera().eye.add_scaled(self.ray(), depth))
    }
}
