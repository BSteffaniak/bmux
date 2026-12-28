//! [`Raster3d`]: scenes in, a painted frame out.

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bmux_render_policy::{Backend as Setting, Settings};
use bmux_tui::capabilities::DisplayCapabilities;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::gpu_layer::{GpuContextToken, GpuLayer};
use bmux_tui::image::{ImageKey, ImagePayload};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::Style;
use bmux_tui_components::raster3d::{
    self as core, Backend, BackendProvider, BackendRequest, BuildError, CellFrame, CellPixelsView,
    CellTags, Choice, ColorHold, Dither, Drawn, Environment, Fallback, FrameBuffer, Output,
    Palette, Provided, Recorder, Rejected, RenderError, Report, SceneList, View, cpu_backend,
};
use bmux_tui_components::world::Camera;

use crate::scene::Scene;
use crate::settings;

/// A cell's height for its width where the display does not say.
const CELL_ASPECT: f64 = 2.0;

/// Everything a program may say about how its views are drawn; unsaid, it is chosen.
#[derive(Debug, Clone)]
pub struct Raster3dBuilder {
    backend: Backend,
    settings: Option<Settings>,
    fallback: Fallback,
    outputs: Vec<Output>,
    samples: u8,
    density: Option<[u16; 2]>,
    palette: Option<Palette>,
    dither: Dither,
    quantize: u8,
    hold: u8,
    latency: u8,
    sixel_colors: Option<u16>,
    keep_pixels: bool,
    cells_from_image: bool,
    cells_under_textures: bool,
    aspect: Option<f64>,
    display: Option<DisplayCapabilities>,
    key: Option<String>,
}

impl Default for Raster3dBuilder {
    fn default() -> Self {
        Self {
            backend: Backend::Auto,
            settings: None,
            fallback: Fallback::Cpu,
            outputs: Vec::new(),
            samples: 1,
            density: None,
            palette: None,
            dither: Dither::None,
            quantize: 0,
            hold: 0,
            latency: 0,
            sixel_colors: None,
            keep_pixels: false,
            cells_from_image: false,
            cells_under_textures: true,
            aspect: None,
            display: None,
            key: None,
        }
    }
}

impl Raster3dBuilder {
    /// Who draws. It wins over the settings.
    #[must_use]
    pub fn backend(mut self, backend: Backend) -> Self {
        self.backend = backend;
        self
    }

    /// The settings to follow, instead of the process's
    /// ([`install_settings`](crate::install_settings)).
    #[must_use]
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = Some(settings);
        self
    }

    /// What happens where the backend asked for cannot draw.
    #[must_use]
    pub const fn fallback(mut self, fallback: Fallback) -> Self {
        self.fallback = fallback;
        self
    }

    /// How the views are shown, if the display can; otherwise as the next
    /// [`Self::or_output`].
    #[must_use]
    pub fn output(mut self, output: Output) -> Self {
        self.outputs.clear();
        self.or_output(output)
    }

    /// How they are shown where the display shows none of the outputs before.
    #[must_use]
    pub fn or_output(mut self, output: Output) -> Self {
        self.outputs.push(output);
        self
    }

    /// Average `samples` samples for each pixel: 1, 2, 4, 8 or 16.
    #[must_use]
    pub const fn supersample(mut self, samples: u8) -> Self {
        self.samples = samples;
        self
    }

    /// Pixels per cell (columns, rows) of an image. Cells have as many as their glyphs show.
    #[must_use]
    pub const fn density(mut self, density: [u16; 2]) -> Self {
        self.density = Some(density);
        self
    }

    /// The colours cells may have.
    #[must_use]
    pub const fn palette(mut self, palette: Palette) -> Self {
        self.palette = Some(palette);
        self
    }

    /// How a palette shows the colours it does not have.
    #[must_use]
    pub const fn dither(mut self, dither: Dither) -> Self {
        self.dither = dither;
        self
    }

    /// Round the cells' colours to steps of `step`, which sends less to a terminal.
    #[must_use]
    pub const fn quantize(mut self, step: u8) -> Self {
        self.quantize = step;
        self
    }

    /// Keep what a cell shows while its new colours are within `threshold` of that.
    #[must_use]
    pub const fn hold(mut self, threshold: u8) -> Self {
        self.hold = threshold;
        self
    }

    /// Let what a GPU draws be up to `frames` frames late, so the program need not wait for it.
    #[must_use]
    pub const fn frame_latency(mut self, frames: u8) -> Self {
        self.latency = frames;
        self
    }

    /// The most colours of a sixel image that has more.
    #[must_use]
    pub const fn sixel_colors(mut self, colors: u16) -> Self {
        self.sixel_colors = Some(colors);
        self
    }

    /// Keep the pixels the cells are made of, for [`Shown::paint_with`], [`Shown::pixels`] and
    /// [`Shown::depth`].
    #[must_use]
    pub const fn keep_pixels(mut self, on: bool) -> Self {
        self.keep_pixels = on;
        self
    }

    /// Take the cells under an image from it instead of drawing the view again for them: faster,
    /// and less smooth. Where the window samples a texture they are drawn all the same.
    #[must_use]
    pub const fn cells_from_image(mut self, on: bool) -> Self {
        self.cells_from_image = on;
        self
    }

    /// Whether to draw the cells under a texture that the window samples itself (`true` unless
    /// told). They cost most of what such a frame costs the CPU.
    ///
    /// `false` is for a program that alone looks at its frames, not for one that records or
    /// mirrors them: there is nothing under the texture then, neither [`Shown::cells`] nor what
    /// is made of them ([`Shown::tags`], [`Shown::depth`]). As soon as there is no texture, as
    /// when the GPU is lost, there are cells again.
    #[must_use]
    pub const fn cells_under_textures(mut self, on: bool) -> Self {
        self.cells_under_textures = on;
        self
    }

    /// A cell's height for its width, instead of what the display says (2 if it does not).
    #[must_use]
    pub const fn cell_aspect(mut self, aspect: f64) -> Self {
        self.aspect = Some(aspect);
        self
    }

    /// Draw for `display`, whatever the frames painted into declare.
    #[must_use]
    pub const fn display(mut self, display: DisplayCapabilities) -> Self {
        self.display = Some(display);
        self
    }

    /// What the views' images are called, `key-0` on. Unset, a name no other [`Raster3d`] of
    /// this process has.
    #[must_use]
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Ready to draw. No GPU is looked for yet.
    ///
    /// # Errors
    ///
    /// * [`BuildError::Supersample`] or [`BuildError::Density`] for what cannot be drawn
    pub fn build(self) -> Result<Raster3d, BuildError> {
        // Everything but the backend is checked the same way for any display.
        self.view(None, &Settings::default(), Chosen::Reference)?;
        Ok(Raster3d::of(self))
    }

    /// What draws for `display`.
    fn view(
        &self,
        display: Option<DisplayCapabilities>,
        settings: &Settings,
        chosen: Chosen,
    ) -> Result<core::Raster3d, BuildError> {
        let mut builder = core::Raster3d::builder()
            .backend(self.backend.clone())
            .settings(settings.clone())
            .fallback(self.fallback)
            .supersample(self.samples)
            .dither(self.dither)
            .quantize(self.quantize)
            .hold(self.hold)
            // Measured not to pay for the frames of a scene that moves.
            .diff_readback(false)
            .frame_latency(self.latency)
            .keep_pixels(self.keep_pixels)
            .cells_from_image(self.cells_from_image);
        for &output in &self.outputs {
            builder = builder.or_output(output);
        }
        if let Some(density) = self.density {
            builder = builder.density(density);
        }
        if let Some(palette) = self.palette {
            builder = builder.palette(palette);
        }
        if let Some(colors) = self.sixel_colors {
            builder = builder.sixel_colors(colors);
        }
        let builder = match chosen {
            #[cfg(feature = "gpu")]
            Chosen::Gpu => builder.provider(bmux_raster3d_gpu::GpuProvider::default()),
            other => builder.provider(Cpu(other)),
        };
        builder.build(&display.unwrap_or(DisplayCapabilities::TRUE_COLOR))
    }
}

/// Who draws for a display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chosen {
    /// The CPU, as nothing is declared of the display.
    Reference,
    /// The CPU, until there is a reason to load a GPU's driver.
    Cpu,
    /// What `bmux_raster3d_gpu` decides.
    #[cfg(feature = "gpu")]
    Gpu,
}

impl Chosen {
    /// Whether a window's own GPU may draw.
    #[cfg_attr(not(feature = "gpu"), allow(clippy::unused_self))] // Only a GPU may.
    const fn may_share(self) -> bool {
        #[cfg(feature = "gpu")]
        return matches!(self, Self::Gpu);
        #[cfg(not(feature = "gpu"))]
        return false;
    }

    #[cfg(feature = "gpu")]
    fn of(backend: &Backend, settings: &Settings, display: Option<bool>) -> Self {
        let asked = match backend {
            Backend::Cpu { .. } => return Self::Cpu,
            Backend::Gpu(_) => true,
            Backend::Auto => settings.backend.value == Setting::Gpu,
        };
        match display {
            _ if asked => Self::Gpu,
            None => Self::Reference,
            Some(true) if settings.backend.value != Setting::Cpu => Self::Gpu,
            Some(_) => Self::Cpu,
        }
    }

    #[cfg(not(feature = "gpu"))]
    const fn of(backend: &Backend, settings: &Settings, display: Option<bool>) -> Self {
        let _ = (backend, settings);
        if display.is_none() {
            Self::Reference
        } else {
            Self::Cpu
        }
    }
}

/// Gives the CPU's backend, and why it is that.
struct Cpu(Chosen);

impl BackendProvider for Cpu {
    fn provide(&self, request: &BackendRequest) -> Result<Provided, RenderError> {
        let gpu = matches!(request.backend, Backend::Gpu(_));
        if gpu && request.fallback == Fallback::Fail && self.0 != Chosen::Reference {
            let why = "this program draws 3D scenes without a GPU";
            return Err(RenderError::Unsupported(why.to_owned()));
        }
        let why = match (self.0, &request.backend) {
            (_, Backend::Cpu { .. }) => "the program asked for it".to_owned(),
            (Chosen::Reference, _) => {
                "nothing is known of the display: the same bits everywhere".to_owned()
            }
            _ if request.settings.backend.value == Setting::Cpu => format!(
                "backend = \"cpu\" ({})",
                request.settings.backend.source.as_deref().unwrap_or("set")
            ),
            _ if gpu || request.settings.backend.value == Setting::Gpu => {
                "this program draws 3D scenes without a GPU".to_owned()
            }
            _ => "no GPU driver is loaded unasked where no window shares its own".to_owned(),
        };
        Ok(Provided {
            backend: Box::new(cpu_backend(&request.backend, &request.settings)),
            why,
            rejected: Vec::new(),
        })
    }
}

/// What the views were last drawn for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Target {
    display: Option<DisplayCapabilities>,
    /// The GPU context whose textures the presenter samples.
    shared_gpu: Option<GpuContextToken>,
}

/// Draws 3D scenes, each frame in the best way its display shows.
///
/// ```
/// use bmux_raster3d::{Camera, Environment, Instance, Mesh, MeshRef, Raster3d, Rgb, Vec3};
/// use bmux_tui::{buffer::Buffer, frame::Frame, geometry::Rect, paint::PaintCx};
///
/// let cube = Mesh::cuboid(Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0), Rgb::WHITE);
/// let cube = MeshRef::new(cube);
/// let camera = Camera::new(Vec3::new(4.0, 3.0, 6.0), Vec3::ZERO);
/// let mut raster = Raster3d::new();
/// # let area = Rect::new(0, 0, 40, 12);
/// # let mut buffer = Buffer::empty(area);
/// # let mut frame = Frame::new(&mut buffer);
/// # let cx = &mut PaintCx::new(&mut frame);
///
/// // In a paint:
/// raster.paint(cx, area, &camera, &Environment::DEFAULT, |scene, _cx| {
///     scene.draw(&cube, &Instance::IDENTITY);
/// })?;
/// # Ok::<(), bmux_raster3d::RenderError>(())
/// ```
///
/// Keep one for as long as its views show: it holds buffers, colours and what was measured.
#[derive(Debug)]
pub struct Raster3d {
    options: Raster3dBuilder,
    key: String,
    drawing: Option<(Target, core::Raster3d)>,
    window: Option<Window>,
    recorder: Recorder,
    preview: bool,
}

impl Default for Raster3d {
    fn default() -> Self {
        Self::new()
    }
}

impl Raster3d {
    /// One that chooses everything itself. Nothing is loaded yet.
    #[must_use]
    pub fn new() -> Self {
        Self::of(Raster3dBuilder::default())
    }

    /// Say something about how to draw.
    #[must_use]
    pub fn builder() -> Raster3dBuilder {
        Raster3dBuilder::default()
    }

    fn of(options: Raster3dBuilder) -> Self {
        // It names images and never reaches a drawn cell.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let key = options.key.clone().unwrap_or_else(|| {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            format!("raster3d-{number}")
        });
        Self {
            options,
            key,
            drawing: None,
            window: None,
            recorder: Recorder::new(),
            preview: false,
        }
    }

    /// What was chosen for the last frame and why, and what draws now; `None` before the first.
    #[must_use]
    pub fn report(&self) -> Option<Report> {
        let (_, drawing) = self.drawing.as_ref()?;
        let Some(window) = &self.window else {
            return Some(drawing.report());
        };
        Some(window.report(drawing))
    }

    /// Wait up to `timeout` for a window's GPU that is being prepared, while pixels are sent to
    /// it instead; whether nothing is being prepared any more. For tools and tests: drawing
    /// never needs it.
    pub fn settle(&mut self, timeout: Duration) -> bool {
        self.window
            .as_mut()
            .is_none_or(|window| window.gpu.settle(timeout))
    }

    /// Have the next frame leave no trace: the frames after it are the same as without it. For a
    /// glimpse of something else, or a frame between two others.
    ///
    /// `raster.preview().paint(..)`
    pub const fn preview(&mut self) -> &mut Self {
        self.preview = true;
        self
    }

    /// Draw what `record` says there is, as seen by `camera`, over `area` (local to `cx`).
    ///
    /// `record` is called once, and may paint through its `cx`, as to record pictures it puts
    /// into the scene.
    ///
    /// # Errors
    ///
    /// * If nothing could draw it: a backend asked for without a [`Fallback`]
    pub fn paint<'f, 'b>(
        &mut self,
        cx: &mut PaintCx<'f, 'b>,
        area: Rect,
        camera: &Camera,
        environment: &Environment,
        record: impl FnOnce(&mut Scene<'_>, &mut PaintCx<'f, 'b>),
    ) -> Result<Shown, RenderError> {
        let shown = self.draw(cx, area, camera, environment, record)?;
        shown.paint(cx);
        Ok(shown)
    }

    /// [`Self::paint`] without painting: see [`Shown::paint`] and [`Shown::paint_with`].
    ///
    /// # Errors
    ///
    /// * As for [`Self::paint`]
    pub fn draw<'f, 'b>(
        &mut self,
        cx: &mut PaintCx<'f, 'b>,
        area: Rect,
        camera: &Camera,
        environment: &Environment,
        record: impl FnOnce(&mut Scene<'_>, &mut PaintCx<'f, 'b>),
    ) -> Result<Shown, RenderError> {
        let shown = self.draw_views(cx, |views| {
            views.add(area, camera, environment, record);
        })?;
        Ok(shown.into_iter().next().unwrap_or_default())
    }

    /// Draw several views of one moment, faster than one after the other, and paint each over
    /// its area. A view keeps its history by its place among them.
    ///
    /// ```ignore
    /// raster.views(cx, |views| {
    ///     for seat in &seats {
    ///         views.add(seat.area, &seat.camera, &day, |scene, _cx| seat.record(scene));
    ///     }
    /// })?;
    /// ```
    ///
    /// # Errors
    ///
    /// * As for [`Self::paint`]
    pub fn views<'f, 'b>(
        &mut self,
        cx: &mut PaintCx<'f, 'b>,
        add: impl FnOnce(&mut Views<'_, 'f, 'b>),
    ) -> Result<Vec<Shown>, RenderError> {
        let shown = self.draw_views(cx, add)?;
        for shown in &shown {
            shown.paint(cx);
        }
        Ok(shown)
    }

    /// [`Self::views`] without painting them.
    ///
    /// # Errors
    ///
    /// * As for [`Self::paint`]
    pub fn draw_views<'f, 'b>(
        &mut self,
        cx: &mut PaintCx<'f, 'b>,
        add: impl FnOnce(&mut Views<'_, 'f, 'b>),
    ) -> Result<Vec<Shown>, RenderError> {
        let target = Target {
            display: self.options.display.or_else(|| cx.display()),
            shared_gpu: cx.shared_gpu(),
        };
        self.retarget(target)?;
        let mut views = Views {
            cx,
            studio: self.studio(target),
        };
        add(&mut views);
        let recorded = views.studio.recorded;
        self.drawn(&recorded)
    }

    /// Draw a view of `size` cells outside any frame, for a file or a test. Unless a
    /// [display](Raster3dBuilder::display) was named it is the reference's: the same everywhere.
    ///
    /// # Errors
    ///
    /// * As for [`Self::paint`]
    pub fn render(
        &mut self,
        size: Size,
        camera: &Camera,
        environment: &Environment,
        record: impl FnOnce(&mut Scene<'_>),
    ) -> Result<Shown, RenderError> {
        let target = Target {
            display: self.options.display,
            shared_gpu: None,
        };
        self.retarget(target)?;
        let mut studio = self.studio(target);
        let area = Rect::new(0, 0, size.width, size.height);
        studio.record(area, camera, environment, record);
        let recorded = studio.recorded;
        Ok(self.drawn(&recorded)?.pop().unwrap_or_default())
    }

    /// Have what draws for `target`.
    fn retarget(&mut self, target: Target) -> Result<(), RenderError> {
        if self
            .drawing
            .as_ref()
            .is_some_and(|(made, _)| *made == target)
        {
            return Ok(());
        }
        let options = &self.options;
        let reference = Settings::default();
        let settings = match (&options.settings, target.display) {
            (Some(settings), _) => settings,
            (None, Some(_)) => settings::current(),
            (None, None) => &reference,
        };
        let shares = target.display.map(|_| target.shared_gpu.is_some());
        let chosen = Chosen::of(&options.backend, settings, shares);
        let drawing =
            options
                .view(target.display, settings, chosen)
                .map_err(|error| match error {
                    BuildError::Backend(error) => error,
                    error => RenderError::Unsupported(error.to_string()),
                })?;
        self.window = None;
        if chosen.may_share()
            && let Some(token) = target.shared_gpu
            && drawing.output() == Output::Presenter
        {
            let cells = Raster3dBuilder {
                outputs: vec![Output::AutoCells],
                ..options.clone()
            };
            // What a cell shows is needed at once, also by the pointer: never from the GPU.
            let cells = cells
                .backend(match &options.backend {
                    Backend::Cpu { .. } => options.backend.clone(),
                    _ => Backend::CPU,
                })
                .view(target.display, settings, Chosen::Cpu);
            let density = options.density.or_else(|| {
                let cell = target.display?.graphics.cell?;
                Some(cell.map(|side| side.clamp(1, MOST_DENSITY)))
            });
            if let (Ok(cells), Some(density)) = (cells, density) {
                self.window = Some(Window {
                    cells,
                    density,
                    samples: options.samples,
                    bare: !options.cells_under_textures,
                    gpu: Sharing::new(token, &options.backend, settings),
                });
            }
        }
        self.drawing = Some((target, drawing));
        Ok(())
    }

    fn studio(&mut self, target: Target) -> Studio<'_> {
        let cell = target.display.and_then(|display| display.graphics.cell);
        let aspect = self.options.aspect.unwrap_or_else(|| match cell {
            Some([width, height]) if width > 0 && height > 0 => {
                f64::from(height) / f64::from(width)
            }
            _ => CELL_ASPECT,
        });
        Studio {
            recorder: &mut self.recorder,
            aspect,
            recorded: Vec::new(),
        }
    }

    /// Draw the `areas` that were recorded.
    fn drawn(&mut self, areas: &[Recorded]) -> Result<Vec<Shown>, RenderError> {
        let preview = std::mem::take(&mut self.preview);
        let Some((_, drawing)) = &mut self.drawing else {
            return Ok(Vec::new());
        };
        // Areas without a cell keep their place, and their number.
        let seen: Vec<_> = areas.iter().filter(|view| view.scene.is_some()).collect();
        let recorder = &mut self.recorder;
        let layers = self
            .window
            .as_mut()
            .and_then(|window| window.layers(recorder, &seen));
        if let Some(window) = self.window.as_mut().filter(|_| !preview) {
            window.gpu.truncate(seen.len());
        }
        let bare = layers.is_some() && self.window.as_ref().is_some_and(|window| window.bare);
        let drawing = match &mut self.window {
            Some(window) if layers.is_some() => &mut window.cells,
            _ => drawing,
        };
        let scene = |view: usize, density| seen[view].at(recorder, density);
        let drawn = match (seen.len(), preview) {
            (0, _) => Vec::new(),
            _ if bare => Vec::new(),
            (views, true) => drawing.preview_views(views, scene)?,
            (views, false) => drawing.draw_views(views, scene)?,
        };
        let mut layers = layers.unwrap_or_default().into_iter();
        let mut drawn = drawn.into_iter();
        let shown = areas.iter().enumerate().map(|(number, view)| Shown {
            drawn: view.scene.as_ref().and_then(|_| drawn.next()),
            layer: view.scene.as_ref().and_then(|_| layers.next()),
            area: view.area,
            key: ImageKey::new(format!("{}-{number}", self.key)),
        });
        Ok(shown.collect())
    }
}

/// A view as it is to be drawn.
struct Recorded {
    area: Rect,
    camera: Camera,
    aspect: f64,
    /// Its scene for half blocks; `None` for an area without a cell.
    scene: Option<Arc<SceneList>>,
}

impl Recorded {
    /// The scene at `density` pixels per cell.
    fn at(&self, recorder: &mut Recorder, density: [u16; 2]) -> Arc<SceneList> {
        let Some(scene) = &self.scene else {
            return Arc::default();
        };
        if density == HALF_BLOCKS {
            return Arc::clone(scene);
        }
        let view = View::with_density(&self.camera, self.area.size(), self.aspect, density);
        recorder.begin_again(scene, view.as_ref(), density);
        recorder.finish()
    }
}

/// The density scenes are recorded at: the one that shows everywhere.
const HALF_BLOCKS: [u16; 2] = [1, 2];

/// A window's cell is not taken for finer than this.
const MOST_DENSITY: u16 = 64;

/// Views drawn on the GPU of the window that shows them, which samples what was drawn, over
/// cells from the CPU: they say what a pointer hits, and are what everyone else sees.
#[derive(Debug)]
struct Window {
    cells: core::Raster3d,
    density: [u16; 2],
    samples: u8,
    /// Whether textures have no cells under them.
    bare: bool,
    gpu: Sharing,
}

impl Window {
    /// `views` as layers, all of them or, if one cannot be, none.
    fn layers(&mut self, recorder: &mut Recorder, views: &[&Recorded]) -> Option<Vec<Layer>> {
        let samples = core::supersamples(self.samples)?;
        let scenes: Vec<_> = views
            .iter()
            .map(|view| view.at(recorder, self.density))
            .collect();
        self.gpu.draw(&scenes, samples)
    }

    /// The report of a frame, which `other` drew if this could not.
    fn report(&self, other: &core::Raster3d) -> Report {
        let why = self.gpu.why_not();
        let drew = if why.is_some() { other } else { &self.cells };
        let mut report = drew.report();
        let [columns, rows] = self.density;
        let layer = "a texture the window samples itself";
        if why.is_none()
            && let Some(cells) = report.choices.iter_mut().find(|c| c.about == "backend")
        {
            "for the cells, which are needed at once; the window's GPU draws the image"
                .clone_into(&mut cells.why);
        }
        report.choices.push(why.map_or_else(
            || Choice {
                about: "image",
                chosen: layer.to_owned(),
                why: format!(
                    "the window shares its GPU; {columns} x {rows} pixels per cell{}",
                    if self.bare { ", no cells under it" } else { "" }
                ),
                rejected: Vec::new(),
            },
            |why| Choice {
                about: "image",
                chosen: "pixels sent to the window".to_owned(),
                why: "every window shows them".to_owned(),
                rejected: vec![Rejected::new(layer, why)],
            },
        ));
        report
    }
}

/// A view in a texture.
#[derive(Debug, Clone)]
struct Layer {
    context: GpuContextToken,
    source: Arc<dyn Any + Send + Sync>,
    generation: u64,
}

/// The GPU shared with a window.
#[cfg(feature = "gpu")]
#[derive(Debug)]
struct Sharing {
    token: GpuContextToken,
    gpu: bmux_raster3d_gpu::PreparedLayers,
    /// Why the last frame was not drawn on it.
    failed: Option<String>,
}

#[cfg(feature = "gpu")]
impl Sharing {
    fn new(token: GpuContextToken, backend: &Backend, settings: &Settings) -> Self {
        Self {
            token,
            gpu: bmux_raster3d_gpu::PreparedLayers::new(token, backend, settings),
            failed: None,
        }
    }

    fn draw(&mut self, scenes: &[Arc<SceneList>], samples: [u16; 2]) -> Option<Vec<Layer>> {
        let drawn = self.gpu.draw(scenes, samples);
        self.failed = drawn.as_ref().err().cloned();
        let layers = drawn.ok()?.into_iter().map(|texture| Layer {
            context: self.token,
            generation: texture.generation,
            source: texture,
        });
        Some(layers.collect())
    }

    /// Let go of what views from `number` on were drawn into.
    fn truncate(&mut self, number: usize) {
        self.gpu.truncate(number);
    }

    fn settle(&mut self, timeout: Duration) -> bool {
        self.gpu.settle(timeout)
    }

    fn why_not(&self) -> Option<&str> {
        self.failed.as_deref()
    }
}

/// Without the `gpu` feature there is none.
#[cfg(not(feature = "gpu"))]
#[derive(Debug)]
struct Sharing;

#[cfg(not(feature = "gpu"))]
// Its methods are used like those of the one that draws, so they look the same.
#[allow(
    clippy::needless_pass_by_ref_mut,
    clippy::unnecessary_wraps,
    clippy::unused_self
)]
impl Sharing {
    const fn new(_: GpuContextToken, _: &Backend, _: &Settings) -> Self {
        Self
    }

    const fn draw(&mut self, _: &[Arc<SceneList>], _: [u16; 2]) -> Option<Vec<Layer>> {
        None
    }

    const fn settle(&mut self, _: Duration) -> bool {
        true
    }

    const fn truncate(&mut self, _: usize) {}

    const fn why_not(&self) -> Option<&str> {
        Some("this program links no GPU renderer for 3D scenes")
    }
}

/// Records views.
struct Studio<'r> {
    recorder: &'r mut Recorder,
    aspect: f64,
    recorded: Vec<Recorded>,
}

impl Studio<'_> {
    fn record(
        &mut self,
        area: Rect,
        camera: &Camera,
        environment: &Environment,
        record: impl FnOnce(&mut Scene<'_>),
    ) {
        let cells = area.size();
        let scene = (cells.width > 0 && cells.height > 0).then(|| {
            let view = View::with_density(camera, cells, self.aspect, HALF_BLOCKS);
            match &view {
                Some(view) => self.recorder.begin(view, environment),
                None => self.recorder.begin_blank(cells, HALF_BLOCKS, environment),
            }
            record(&mut Scene {
                recorder: self.recorder,
                view,
            });
            self.recorder.finish()
        });
        self.recorded.push(Recorded {
            area,
            camera: *camera,
            aspect: self.aspect,
            scene,
        });
    }
}

/// Takes the views of one frame: see [`Raster3d::views`].
pub struct Views<'r, 'f, 'b> {
    cx: &'r mut PaintCx<'f, 'b>,
    studio: Studio<'r>,
}

impl<'f, 'b> Views<'_, 'f, 'b> {
    /// Add a view, as [`Raster3d::paint`].
    pub fn add(
        &mut self,
        area: Rect,
        camera: &Camera,
        environment: &Environment,
        record: impl FnOnce(&mut Scene<'_>, &mut PaintCx<'f, 'b>),
    ) {
        let cx = &mut *self.cx;
        self.studio
            .record(area, camera, environment, |scene| record(scene, cx));
    }
}

/// A view that was drawn.
#[derive(Debug, Clone)]
pub struct Shown {
    drawn: Option<Drawn>,
    layer: Option<Layer>,
    area: Rect,
    key: ImageKey,
}

impl Default for Shown {
    fn default() -> Self {
        Self {
            drawn: None,
            layer: None,
            area: Rect::new(0, 0, 0, 0),
            key: ImageKey::new(""),
        }
    }
}

impl Shown {
    /// Where it is shown, as it was asked for.
    #[must_use]
    pub const fn area(&self) -> Rect {
        self.area
    }

    /// Paint it.
    pub fn paint(&self, cx: &mut PaintCx<'_, '_>) {
        if let Some(drawn) = &self.drawn {
            drawn.paint(cx, self.area, &self.key);
        }
        self.paint_layer(cx);
    }

    /// Paint it with cells `look` makes of the pixels ([`FrameBuffer::paint_with`]), and its
    /// image, if it has one, over them. For [kept pixels](Raster3dBuilder::keep_pixels);
    /// without, it is painted as by [`Self::paint`].
    ///
    /// The builder's hold, palette and quantization are for the cells made for it. Here `hold`
    /// is the caller's, one for each view.
    pub fn paint_with(
        &self,
        cx: &mut PaintCx<'_, '_>,
        hold: Option<&mut ColorHold>,
        look: impl FnMut(&CellPixelsView<'_>) -> (&'static str, Style),
    ) {
        let Some(drawn) = &self.drawn else {
            return self.paint_layer(cx);
        };
        let Some(pixels) = drawn.pixels() else {
            return self.paint(cx);
        };
        let (x, y) = (i32::from(self.area.x), i64::from(self.area.y));
        pixels.paint_with(cx, x, y, self.area.size(), hold, look);
        drawn.paint_image(cx, self.area, &self.key);
        self.paint_layer(cx);
    }

    fn paint_layer(&self, cx: &mut PaintCx<'_, '_>) {
        if let Some(layer) = &self.layer {
            cx.push_gpu_layer(GpuLayer {
                context: layer.context,
                key: self.key.clone(),
                source: Arc::clone(&layer.source),
                destination: self.area,
                clip: self.area,
                z: 0,
                generation: layer.generation,
                // The cells below say it.
                fallback: None,
            });
        }
    }

    /// Keep what was painted over `areas` of the view above its image, as text and panels are
    /// above cells by themselves.
    pub fn cover(&self, cx: &mut PaintCx<'_, '_>, areas: impl IntoIterator<Item = Rect>) {
        if self.image().is_some() || self.layer.is_some() {
            for area in areas {
                cx.occlude_images(LocalRect::terminal(area));
            }
        }
    }

    /// Its cells: what is shown, or what lies under the image.
    #[must_use]
    pub fn cells(&self) -> Option<&Arc<CellFrame>> {
        self.drawn.as_ref().and_then(Drawn::cells)
    }

    /// Its image, if it is shown as one. A window that shares its GPU samples a texture instead,
    /// and there is none.
    #[must_use]
    pub fn image(&self) -> Option<&ImagePayload> {
        self.drawn.as_ref().and_then(Drawn::image)
    }

    /// The pixels its cells are made of, if they are
    /// [kept](Raster3dBuilder::keep_pixels).
    #[must_use]
    pub fn pixels(&self) -> Option<&Arc<FrameBuffer>> {
        self.drawn.as_ref().and_then(Drawn::pixels)
    }

    /// The tags the upper and the lower half of the view's cell `(x, y)` show, for a pointer.
    #[must_use]
    pub fn tags(&self, x: u16, y: u16) -> Option<[u32; 2]> {
        self.cells()?.cell_tags(x, y)
    }

    /// How far away what the middle of the view's cell `(x, y)` shows is, along the camera's
    /// direction. `None` where that is the background, outside the view, and without
    /// [kept pixels](Raster3dBuilder::keep_pixels).
    #[must_use]
    pub fn depth(&self, x: u16, y: u16) -> Option<f64> {
        let pixels = self.pixels()?;
        let (cells, size) = (self.area.size(), pixels.pixels());
        if x >= cells.width || y >= cells.height {
            return None;
        }
        let [across, down] = [size.width / cells.width, size.height / cells.height];
        pixels.depth(x * across + across / 2, y * down + down / 2)
    }
}
