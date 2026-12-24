//! The city racer (`bmux_tui_components`' `city_racer` example) in a bterm window: the same
//! game and front end, presented by bterm's GPU renderer. The renderer declares that it draws
//! pictures, so the racer draws its 3D view again at the window's pixel density and stages it
//! as an image over the half-block cells (which stay the fallback and what the pointer hits);
//! the renderer shows that image from a texture of its own, at full resolution.
//!
//! Run with `cargo run --release -p bterm_native_renderer --example city_racer_window`.
//! Keys are the racer's (arrows or WASD drive, space is the handbrake, `c` changes the camera,
//! `m` the map, `t` the time of day, `p` or Esc pauses, `q` quits); the window reports key
//! releases, so holds are exact. The time of day, its lights, the particles and the billboards
//! are drawn into the full-resolution view too. Flags: `--cells` (half-block cells only, as a
//! terminal shows), `--density WxH` (pixels per cell of the view; by default the window's cell
//! size, scaled down to at most `--budget` pixels, 2.5 million by default, since the view is
//! drawn on the CPU), `--fps N`, `--seed N`, `--free`, `--stats`,
//! `--time day|dusk|night|rain|cycle`, `--high-contrast`, `--reduced-motion`.

// The game and its front end are the terminal example's; this window uses part of them, and
// their lints are checked where they are compiled as that example.
#[allow(dead_code, clippy::all)]
#[path = "../../tui-components/examples/city_racer/game/mod.rs"]
mod game;
#[allow(dead_code, clippy::all)]
#[path = "../../tui-components/examples/city_racer/racer/mod.rs"]
mod racer;

use bmux_keyboard::csi_u::KeyEventKind;
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::{
    damage::Damage,
    event::{Event, FocusEvent, MouseButton, MouseEvent, MouseEventKind},
    geometry::{Point, Rect},
    native_picture::PictureCapabilities,
    presentation::PresentationState,
};
use bterm_native_platform::{
    PlatformError, PlatformEvent, WindowApplication, WindowContext, WindowOptions,
    input::{InputEvent, KeyPhase, LogicalKey, NamedKey, PointerButton, ScrollDelta},
};
use bterm_native_renderer::{NativeRenderer, RenderError, RendererOptions};
use std::time::{Duration, Instant};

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

struct Window {
    racer: Racer,
    presentation: PresentationState,
    renderer: Option<NativeRenderer>,
    /// Pixels per cell given with `--density`, else from the window.
    density: Option<[u16; 2]>,
    /// The most pixels the view is drawn with.
    budget: u32,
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
            let renderer = switchy_async::owned::block_on(NativeRenderer::new(
                std::sync::Arc::new(context.surface_target()),
                RendererOptions {
                    size: metrics.physical_size,
                    scale_factor: metrics.scale_factor as f32,
                    ..RendererOptions::default()
                },
            ))
            .map_err(application_error)?;
            self.renderer = Some(renderer);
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
            self.density
                .unwrap_or_else(|| density(cell, area, self.budget))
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
            let mode = pixels.map_or_else(
                || "cells".to_owned(),
                |[dx, dy]| format!("{dx}x{dy} pixels per cell"),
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
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--cells" => cells_only = true,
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
            cells_only,
            pointer: None,
            pressed: false,
            startup_retries: 0,
            frames: Vec::new(),
        },
    )?;
    Ok(())
}
