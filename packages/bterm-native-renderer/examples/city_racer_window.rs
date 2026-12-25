//! The city racer (`bmux_tui_components`' `city_racer` example) in a bterm window: the same
//! game and front end, presented by bterm's GPU renderer. The renderer declares that it draws
//! pictures, so the racer draws its 3D view again at the window's pixel density and shows it
//! over the half-block cells (which stay the fallback and what the pointer hits).
//!
//! That view is drawn by `bmux_raster3d_gpu` on the renderer's own GPU context, at every pixel of
//! the window, and handed over as a texture (`bmux_tui::gpu_layer`): no pixel crosses the
//! bus. Where there is no GPU to share, or with `--cpu-view`, the CPU draws it as an image, within
//! a budget. When the device is lost, the window goes on with a new renderer.
//!
//! Run with `cargo run --release -p bterm_native_renderer --example city_racer_window`.
//! Keys are the racer's (arrows or WASD drive, space is the handbrake, `c` changes the camera,
//! `m` the map, `t` the time of day, `p` or Esc pauses, `q` quits); the window reports key
//! releases, so holds are exact. The time of day, its lights, the particles and the billboards
//! are drawn into the full-resolution view too. Flags: `--cells` (half-block cells only, as a
//! terminal shows), `--density WxH` (pixels per cell of the view; by default the window's cell
//! size, on the CPU scaled down to at most `--budget` pixels, 2.5 million by default),
//! `--cpu-view`, `--fps N`, `--seed N`, `--free`, `--stats`,
//! `--time day|dusk|night|rain|cycle`, `--high-contrast`, `--reduced-motion`,
//! `--lose-device SECONDS` (pretend that the GPU is lost then).
//!
//! `--bench WxH FRAMES` draws that many frames of a race at that size without a window and prints
//! what they took as JSON: the CPU's time for whole frames, and the GPU's for the view and
//! for the window where it can time itself.

// The game and its front end are the terminal example's; this window uses part of them, and
// their lints are checked where they are compiled as that example.
#[allow(dead_code, clippy::all)]
#[path = "../../tui-components/examples/city_racer/game/mod.rs"]
mod game;
#[allow(dead_code, clippy::all)]
#[path = "../../tui-components/examples/city_racer/racer/mod.rs"]
mod racer;

use bmux_frontend_runtime::geometry::PhysicalSize;
use bmux_gpu::{GpuContext, wgpu};
use bmux_keyboard::csi_u::KeyEventKind;
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_raster3d_gpu::{GpuRaster3d, SceneTargets, Wanted};
use bmux_tui::{
    damage::Damage,
    event::{Event, FocusEvent, MouseButton, MouseEvent, MouseEventKind},
    geometry::{Point, Rect},
    native_picture::PictureCapabilities,
    presentation::PresentationState,
};
use bmux_tui_components::raster3d::SceneList;
use bterm_native_platform::{
    PlatformError, PlatformEvent, WindowApplication, WindowContext, WindowOptions,
    input::{InputEvent, KeyPhase, LogicalKey, NamedKey, PointerButton, ScrollDelta},
};
use bterm_native_renderer::{NativeRenderer, RenderError, RendererOptions};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use racer::scene3d::{ViewLayer, ViewLayers};
use racer::{Handled, Options, Racer};

fn application_error(error: impl std::fmt::Display) -> PlatformError {
    PlatformError::Application(error.to_string())
}

/// Pixels per cell for a window of `cell` pixels per cell drawing `cells`: the cell size,
/// scaled down evenly until the view holds at most `budget` pixels.
fn density(cell: [f32; 2], cells: Rect, budget: u32) -> [u16; 2] {
    let [cw, ch] = cell.map(|size| size.round().max(1.0));
    let pixels = cw * ch * f32::from(cells.width.max(1)) * f32::from(cells.height.max(1));
    let scale = (budget as f32 / pixels).sqrt().min(1.0);
    [
        (cw * scale).floor().clamp(1.0, 64.0) as u16,
        (ch * scale).floor().clamp(1.0, 64.0) as u16,
    ]
}

/// Draws the racer's view on a renderer's GPU context.
struct GpuView {
    raster: GpuRaster3d,
    targets: SceneTargets,
    /// How long the GPU took for the views it has told of, for `--bench`.
    times: Option<Times>,
}

type Times = Arc<Mutex<Vec<Duration>>>;

impl GpuView {
    /// Layers for `renderer`, unless it has no context to share or cannot draw scenes.
    fn layers(renderer: &NativeRenderer, times: Option<Times>) -> Option<ViewLayers> {
        let token = renderer.picture_capabilities().shared_gpu?;
        let context: &GpuContext = renderer.context();
        let raster = GpuRaster3d::new(context)
            .inspect_err(|error| eprintln!("the CPU draws the view: {error}"))
            .ok()?;
        let mut view = Self {
            raster,
            targets: SceneTargets::new(context),
            times,
        };
        Some(ViewLayers {
            context: token,
            draw: Box::new(move |scene| view.draw(scene)),
        })
    }

    /// Submitted to the queue the window is drawn on, before it: that order is all they need.
    fn draw(&mut self, scene: &SceneList) -> Option<ViewLayer> {
        let context = self.raster.context().clone();
        if context.is_lost() {
            return None;
        }
        let mut encoder = context
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let wanted = Wanted {
            scene: false,
            shown: true,
        };
        self.raster
            .render_into(&mut encoder, scene, &mut self.targets, wanted)
            .inspect_err(|error| eprintln!("the CPU draws this view: {error}"))
            .ok()?;
        let submission = context.queue().submit([encoder.finish()]);
        self.raster.submitted(&submission);
        if let Some(times) = &self.times
            && let (Some(time), Ok(mut times)) = (self.raster.gpu_time(), times.lock())
        {
            times.push(time);
        }
        let shared = self.targets.share()?;
        Some(ViewLayer {
            generation: shared.generation,
            source: shared,
        })
    }
}

struct Window {
    racer: Racer,
    presentation: PresentationState,
    renderer: Option<NativeRenderer>,
    /// Pixels per cell given with `--density`, else from the window.
    density: Option<[u16; 2]>,
    /// The most pixels the view is drawn with on the CPU.
    budget: u32,
    /// Draw the view on the CPU.
    cpu_view: bool,
    /// The renderer's GPU draws the view.
    gpu_view: bool,
    /// When to pretend that the device is lost.
    lose_device: Option<Instant>,
    /// Half-block cells only.
    cells_only: bool,
    pointer: Option<Point>,
    pressed: bool,
    startup_retries: usize,
    /// Recent frame times, for the title.
    frames: Vec<Duration>,
}

impl Window {
    fn capabilities(&self) -> PictureCapabilities {
        match &self.renderer {
            Some(renderer) if !self.cells_only => renderer.picture_capabilities(),
            _ => PictureCapabilities::CELLS_ONLY,
        }
    }

    fn cell_at(&self, x: f64, y: f64) -> Option<Point> {
        let [cw, ch] = self.renderer.as_ref()?.cell_size();
        let (column, row) = (x / f64::from(cw), y / f64::from(ch));
        (column >= 0.0 && row >= 0.0).then(|| {
            Point::new(
                column.min(f64::from(u16::MAX)) as u16,
                row.min(f64::from(u16::MAX)) as u16,
            )
        })
    }

    fn apply(&mut self, context: &WindowContext<'_>, handled: Handled) {
        if handled.quit {
            context.exit();
        }
        if let Some(next) = handled.next_frame {
            context.request_redraw_at(next);
        } else if handled.redraw {
            context.request_redraw();
        }
    }

    fn input(&mut self, context: &WindowContext<'_>, input: InputEvent) {
        let now = Instant::now();
        match input {
            InputEvent::Key(key) => {
                let code = match &key.logical {
                    LogicalKey::Character(text) => match text.chars().next() {
                        Some(ch) => KeyCode::Char(ch.to_ascii_lowercase()),
                        None => return,
                    },
                    LogicalKey::Named(NamedKey::Enter) => KeyCode::Enter,
                    LogicalKey::Named(NamedKey::Escape) => KeyCode::Escape,
                    LogicalKey::Named(NamedKey::Space) => KeyCode::Char(' '),
                    LogicalKey::Named(NamedKey::Left) => KeyCode::Left,
                    LogicalKey::Named(NamedKey::Right) => KeyCode::Right,
                    LogicalKey::Named(NamedKey::Up) => KeyCode::Up,
                    LogicalKey::Named(NamedKey::Down) => KeyCode::Down,
                    _ => return,
                };
                let stroke = KeyStroke {
                    key: code,
                    modifiers: Modifiers {
                        ctrl: key.modifiers.control,
                        alt: key.modifiers.alt,
                        shift: key.modifiers.shift,
                        ..Modifiers::default()
                    },
                };
                let kind = match key.phase {
                    KeyPhase::Press => KeyEventKind::Press,
                    KeyPhase::Repeat => KeyEventKind::Repeat,
                    KeyPhase::Release => KeyEventKind::Release,
                };
                let handled = self.racer.key(stroke, kind, now);
                self.apply(context, handled);
            }
            InputEvent::Focus(focused) => {
                let event = Event::Focus(if focused {
                    FocusEvent::Gained
                } else {
                    FocusEvent::Lost
                });
                let handled = self.racer.handle(&event, now);
                self.apply(context, handled);
            }
            InputEvent::PointerMoved { position } => {
                self.pointer = self.cell_at(position.x, position.y);
                if let (Some(cell), true) = (self.pointer, self.pressed) {
                    let event = Event::Mouse(MouseEvent::new(
                        MouseEventKind::Drag(MouseButton::Left),
                        cell,
                    ));
                    let handled = self.racer.handle(&event, now);
                    self.apply(context, handled);
                }
            }
            InputEvent::PointerButton {
                button: PointerButton::Left,
                phase,
                ..
            } => {
                let Some(cell) = self.pointer else {
                    return;
                };
                self.pressed = phase == KeyPhase::Press;
                let kind = if self.pressed {
                    MouseEventKind::Down(MouseButton::Left)
                } else {
                    MouseEventKind::Up(MouseButton::Left)
                };
                let handled = self
                    .racer
                    .handle(&Event::Mouse(MouseEvent::new(kind, cell)), now);
                self.apply(context, handled);
            }
            InputEvent::Scroll { delta, .. } => {
                let lines = match delta {
                    ScrollDelta::Lines { y, .. } => y,
                    ScrollDelta::Pixels { y, .. } => y / 40.0,
                };
                let (Some(cell), true) = (self.pointer, lines.abs() >= 0.5) else {
                    return;
                };
                let kind = if lines > 0.0 {
                    MouseEventKind::ScrollUp
                } else {
                    MouseEventKind::ScrollDown
                };
                let handled = self
                    .racer
                    .handle(&Event::Mouse(MouseEvent::new(kind, cell)), now);
                self.apply(context, handled);
            }
            _ => {}
        }
    }

    fn frame(&mut self, context: &mut WindowContext<'_>) -> Result<(), PlatformError> {
        let metrics = context.metrics();
        if self.renderer.is_none() {
            let renderer = match switchy_async::owned::block_on(NativeRenderer::new(
                Arc::new(context.surface_target()),
                RendererOptions {
                    size: metrics.physical_size,
                    scale_factor: metrics.scale_factor as f32,
                    ..RendererOptions::default()
                },
            )) {
                Ok(renderer) => renderer,
                // A lost GPU is given a while to come back.
                Err(RenderError::Unavailable(reason, Some(wait))) => {
                    eprintln!("no renderer yet: {reason}");
                    context.request_redraw_at(Instant::now() + wait);
                    return Ok(());
                }
                Err(error) => return Err(application_error(error)),
            };
            let layers = (!self.cpu_view && !self.cells_only)
                .then(|| GpuView::layers(&renderer, None))
                .flatten();
            self.gpu_view = layers.is_some();
            self.racer.layer_with(layers);
            self.renderer = Some(renderer);
        }
        if let Some(renderer) = &self.renderer
            && self.lose_device.is_some_and(|when| Instant::now() >= when)
        {
            self.lose_device = None;
            renderer.context().abandon("--lose-device");
        }
        let capabilities = self.capabilities();
        let renderer = self.renderer.as_mut().expect("renderer created above");
        let cell = renderer.cell_size();
        let size = metrics.physical_size;
        let area = Rect::new(
            0,
            0,
            (size.width as f32 / cell[0]).clamp(1.0, 400.0) as u16,
            (size.height as f32 / cell[1]).clamp(1.0, 200.0) as u16,
        );
        let pixels = (!self.cells_only).then(|| {
            let budget = if self.gpu_view { u32::MAX } else { self.budget };
            self.density.unwrap_or_else(|| density(cell, area, budget))
        });
        self.racer.set_pixel_density(pixels);
        let started = Instant::now();
        let next = self.racer.frame(started);
        self.presentation.resize(area);
        // The frame authority prepares for what this presenter declares it draws.
        self.presentation.set_picture_capabilities(capabilities);
        let racer = &mut self.racer;
        let prepared = self
            .presentation
            .prepare(Damage::Full, |cx| racer.render(cx, area));
        let output = self
            .presentation
            .present_prepared(prepared, |prepared, _| renderer.present(prepared));
        match output {
            Ok(_) => {}
            // The game goes on: the next frame makes a renderer on whatever GPU there is then.
            Err(error) if renderer.context().is_lost() => {
                eprintln!("the GPU is lost ({error}): starting a new renderer");
                self.renderer = None;
                self.presentation.reset();
                context.request_redraw();
                return Ok(());
            }
            Err(RenderError::Surface(reason)) if self.startup_retries < 40 => {
                // The window may not be drawable yet (occluded at startup): try again.
                self.startup_retries += 1;
                eprintln!("surface not ready ({reason}); retrying");
                context.request_redraw_at(Instant::now() + Duration::from_millis(50));
                return Ok(());
            }
            Err(error) => return Err(application_error(error)),
        }
        self.frames.push(started.elapsed());
        if self.frames.len() >= 30 {
            self.frames.sort_unstable();
            let median = self.frames[self.frames.len() / 2];
            let by = if self.gpu_view { "GPU" } else { "CPU" };
            let mode = pixels.map_or_else(
                || "cells".to_owned(),
                |[dx, dy]| format!("{dx}x{dy} pixels per cell by the {by}"),
            );
            context.set_title(&format!(
                "city racer: {mode}, {:.1} ms a frame",
                median.as_secs_f64() * 1000.0
            ));
            self.frames.clear();
        }
        if let Some(next) = next {
            context.request_redraw_at(next);
        }
        Ok(())
    }
}

impl WindowApplication for Window {
    fn event(
        &mut self,
        context: &mut WindowContext<'_>,
        event: PlatformEvent,
    ) -> Result<(), PlatformError> {
        match event {
            PlatformEvent::Resumed => context.request_redraw(),
            PlatformEvent::RedrawRequested => self.frame(context)?,
            PlatformEvent::Resized(metrics) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(metrics.physical_size);
                    renderer
                        .set_scale_factor(metrics.scale_factor as f32)
                        .map_err(application_error)?;
                }
                context.request_redraw();
            }
            PlatformEvent::Input(input) => self.input(context, input),
            PlatformEvent::CloseRequested => context.exit(),
            _ => {}
        }
        Ok(())
    }
}

/// What draws the view of a [`bench`].
enum View {
    Cells,
    /// The CPU, at most this many pixels.
    Cpu(u32),
    Gpu,
}

/// Draw `frames` frames of a race at `size` without a window and print what they took.
fn bench(
    options: Options,
    size: PhysicalSize,
    frames: usize,
    view: View,
) -> Result<(), Box<dyn std::error::Error>> {
    // The first frames build atlases, meshes and pipelines.
    const WARM_UP: usize = 30;
    let mut renderer =
        switchy_async::owned::block_on(NativeRenderer::offscreen(RendererOptions {
            size,
            ..RendererOptions::default()
        }))?;
    renderer.set_telemetry_enabled(true);
    let times = Times::default();
    let mut racer = Racer::driving(options);
    if matches!(view, View::Gpu) {
        let layers = GpuView::layers(&renderer, Some(Arc::clone(&times)));
        racer.layer_with(Some(layers.ok_or("the renderer shares no GPU")?));
    }
    let cell = renderer.cell_size();
    let area = Rect::new(
        0,
        0,
        (size.width as f32 / cell[0]) as u16,
        (size.height as f32 / cell[1]) as u16,
    );
    let pixels = match view {
        View::Cells => None,
        View::Cpu(budget) => Some(density(cell, area, budget)),
        View::Gpu => Some(density(cell, area, u32::MAX)),
    };
    racer.set_pixel_density(pixels);
    let mut presentation = PresentationState::new(area);
    presentation.set_picture_capabilities(match view {
        View::Cells => PictureCapabilities::CELLS_ONLY,
        _ => renderer.picture_capabilities(),
    });
    let mut now = Instant::now();
    let _ = racer.start(now);
    let _ = racer.key(
        KeyStroke {
            key: KeyCode::Up,
            modifiers: Modifiers::default(),
        },
        KeyEventKind::Press,
        now,
    );
    let (mut whole, mut prepare, mut window) = (Vec::new(), Vec::new(), Vec::new());
    for frame in 0..WARM_UP + frames {
        if frame == WARM_UP
            && let Ok(mut times) = times.lock()
        {
            times.clear();
        }
        // The game's clock, not the bench's: every run draws the same race.
        now += Duration::from_nanos(16_666_667);
        let _ = racer.frame(now);
        let started = Instant::now();
        let prepared = presentation.prepare(Damage::Full, |cx| racer.render(cx, area));
        let ready = started.elapsed();
        let report = presentation
            .present_prepared(prepared, |prepared, _| renderer.present(prepared))?
            .ok_or("no frame")?;
        if frame >= WARM_UP {
            whole.push(started.elapsed());
            prepare.push(ready);
            window.extend(
                report
                    .telemetry
                    .filter(|sample| sample.gpu_timed > 0)
                    .map(|sample| Duration::from_nanos(sample.gpu_frame_ns)),
            );
        }
    }
    let view_times = times.lock().map(|times| times.clone()).unwrap_or_default();
    let median = |mut times: Vec<Duration>| {
        times.sort_unstable();
        times
            .get(times.len() / 2)
            .map(|time| time.as_secs_f64() * 1000.0)
    };
    let cells = u64::from(area.width) * u64::from(area.height);
    println!(
        "{}",
        serde_json::json!({
            "adapter": renderer.adapter_summary(),
            "window": [size.width, size.height],
            "view_pixels": pixels.map(|[x, y]| cells * u64::from(x) * u64::from(y)),
            "frames": frames,
            "frame_ms": median(whole),
            "prepare_ms": median(prepare),
            "gpu_view_ms": median(view_times),
            "gpu_window_ms": median(window),
        })
    );
    Ok(())
}

fn parse<T: std::str::FromStr>(flag: &str, value: Option<String>) -> Result<T, String> {
    value
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut options = Options::default();
    let mut density = None;
    let mut budget = 2_500_000;
    let mut cells_only = false;
    let mut cpu_view = false;
    let mut lose_device = None;
    let mut bench_of = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--cells" => cells_only = true,
            "--cpu-view" => cpu_view = true,
            "--lose-device" => {
                let seconds = parse("--lose-device", args.next())?;
                lose_device = Some(Instant::now() + Duration::try_from_secs_f64(seconds)?);
            }
            "--bench" => {
                let value: String = parse("--bench", args.next())?;
                let (width, height) = value.split_once('x').ok_or("--bench takes WxH FRAMES")?;
                let size = PhysicalSize {
                    width: parse("--bench", Some(width.to_owned()))?,
                    height: parse("--bench", Some(height.to_owned()))?,
                };
                bench_of = Some((size, parse::<usize>("--bench", args.next())?.max(1)));
            }
            "--density" => {
                let value: String = parse("--density", args.next())?;
                let (x, y) = value.split_once('x').ok_or("--density takes WxH")?;
                density = Some([
                    parse::<u16>("--density", Some(x.to_owned()))?.clamp(1, 64),
                    parse::<u16>("--density", Some(y.to_owned()))?.clamp(1, 64),
                ]);
            }
            "--budget" => budget = parse::<u32>("--budget", args.next())?.max(1),
            "--fps" => options.fps = parse::<u32>("--fps", args.next())?.clamp(1, 240),
            "--seed" => options.seed = parse("--seed", args.next())?,
            "--free" => options.race = false,
            "--stats" => options.stats = true,
            "--time" => {
                let name: String = parse("--time", args.next())?;
                options.time = racer::look::TimeOfDay::parse(&name).ok_or_else(|| {
                    format!("--time takes day, dusk, night, rain or cycle, not {name:?}")
                })?;
            }
            "--high-contrast" => options.access.high_contrast = true,
            "--reduced-motion" => options.access.reduced_motion = true,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    if let Some((size, frames)) = bench_of {
        let view = if cells_only {
            View::Cells
        } else if cpu_view {
            View::Cpu(budget)
        } else {
            View::Gpu
        };
        return bench(options, size, frames, view);
    }
    let mut racer = Racer::new(options);
    let _ = racer.start(Instant::now());
    bterm_native_platform::run(
        WindowOptions {
            title: "city racer".into(),
            ..WindowOptions::default()
        },
        Window {
            racer,
            presentation: PresentationState::new(Rect::new(0, 0, 1, 1)),
            renderer: None,
            density,
            budget,
            cpu_view,
            gpu_view: false,
            lose_device,
            cells_only,
            pointer: None,
            pressed: false,
            startup_retries: 0,
            frames: Vec::new(),
        },
    )?;
    Ok(())
}
