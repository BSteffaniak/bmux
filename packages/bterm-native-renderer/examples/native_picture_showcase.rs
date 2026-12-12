//! The resample showcase's live component (a table, source code, a chart or styled text),
//! presented by bterm's GPU renderer: the projected picture is drawn natively, a
//! perspective-correct textured quad at pixel resolution, over the resampled fallback cells
//! a terminal shows. `n` switches between native drawing and the cell resampler.
//!
//! Run with
//! `cargo run --release -p bterm_native_renderer --example native_picture_showcase`.
//! It starts spinning in perspective. Keys are the showcase's: Tab switches the sample, `+` /
//! `-` scale, `r` / `R` rotate, `k` / `K` and `j` / `J` skew, `p` tilts, space spins, `0`
//! resets, arrows pan, `q` or Esc quits; and `n` toggles native drawing. The wheel scales,
//! dragging pans and a click selects the picture cell under it (routed through the cells,
//! which are the same either way).
//!
//! `--measure` instead presents fixed projections in both modes and prints frame times
//! (CPU paint and resample, and renderer CPU plus GPU time, excluding the wait for the
//! display) as CSV, then exits.

// The showcase scene is shared with the terminal example; this window uses only part of it,
// and its lints are checked where it is compiled as an example of its own.
#[allow(dead_code, clippy::all)]
#[path = "../../tui-components/examples/resample_showcase/scene.rs"]
mod scene;
// The scene uses part of the shared showcase support.
#[allow(dead_code, clippy::all)]
#[path = "../../tui-components/examples/showcase_support/mod.rs"]
mod support;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::{
    damage::Damage,
    event::{Event, MouseButton, MouseEvent, MouseEventKind},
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

/// Frames presented before measuring a case, and measured per case.
const WARMUP: usize = 10;
const FRAMES: usize = 60;
/// Projections measured, as the showcase's keys reach them from the identity.
const CASES: [(&str, &str); 4] = [
    ("scale-1.56", "++"),
    ("rotate-30", "rr"),
    ("perspective", "p"),
    ("perspective-rotate-30", "prr"),
];

fn application_error(error: impl std::fmt::Display) -> PlatformError {
    PlatformError::Application(error.to_string())
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyStroke::simple(code))
}

struct Measurement {
    case: usize,
    native: bool,
    frame: usize,
    paint_ns: Vec<u64>,
    render_ns: Vec<u64>,
    texture_renders: u64,
}

struct Showcase {
    scene: scene::Resample,
    presentation: PresentationState,
    renderer: Option<NativeRenderer>,
    native: bool,
    pointer: Option<Point>,
    pressed: bool,
    measure: Option<Measurement>,
    startup_retries: usize,
}

impl Showcase {
    fn new(measure: bool) -> Self {
        let mut scene = scene::Resample::new();
        let now = Instant::now();
        if !measure {
            // Start in perspective, spinning.
            scene.handle(&key(KeyCode::Char('p')), now);
            scene.handle(&key(KeyCode::Char(' ')), now);
        }
        Self {
            scene,
            presentation: PresentationState::new(Rect::new(0, 0, 1, 1)),
            renderer: None,
            native: true,
            pointer: None,
            pressed: false,
            measure: measure.then(|| Measurement {
                case: 0,
                native: true,
                frame: 0,
                paint_ns: Vec::new(),
                render_ns: Vec::new(),
                texture_renders: 0,
            }),
            startup_retries: 0,
        }
    }

    fn capabilities(&self) -> PictureCapabilities {
        match &self.renderer {
            Some(renderer) if self.native => renderer.picture_capabilities(),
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

    fn deliver(&mut self, context: &WindowContext<'_>, event: &Event) {
        let handled = self.scene.handle(event, Instant::now());
        if handled.quit {
            context.exit();
        }
        context.request_redraw();
    }

    fn input(&mut self, context: &WindowContext<'_>, input: InputEvent) {
        match input {
            InputEvent::Key(key) if key.phase != KeyPhase::Release => {
                let code = match &key.logical {
                    LogicalKey::Character(text) => match text.chars().next() {
                        Some('n') => {
                            self.native = !self.native;
                            context.request_redraw();
                            return;
                        }
                        Some(ch) => KeyCode::Char(ch),
                        None => return,
                    },
                    LogicalKey::Named(NamedKey::Tab) => KeyCode::Tab,
                    LogicalKey::Named(NamedKey::Escape) => KeyCode::Escape,
                    LogicalKey::Named(NamedKey::Space) => KeyCode::Char(' '),
                    LogicalKey::Named(NamedKey::Left) => KeyCode::Left,
                    LogicalKey::Named(NamedKey::Right) => KeyCode::Right,
                    LogicalKey::Named(NamedKey::Up) => KeyCode::Up,
                    LogicalKey::Named(NamedKey::Down) => KeyCode::Down,
                    _ => return,
                };
                self.deliver(context, &Event::Key(KeyStroke::simple(code)));
            }
            InputEvent::PointerMoved { position } => {
                self.pointer = self.cell_at(position.x, position.y);
                if let Some(cell) = self.pointer {
                    let kind = if self.pressed {
                        MouseEventKind::Drag(MouseButton::Left)
                    } else {
                        MouseEventKind::Move
                    };
                    self.deliver(context, &Event::Mouse(MouseEvent::new(kind, cell)));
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
                self.deliver(context, &Event::Mouse(MouseEvent::new(kind, cell)));
            }
            InputEvent::Scroll { delta, .. } => {
                let (Some(cell), lines) = (
                    self.pointer,
                    match delta {
                        ScrollDelta::Lines { y, .. } => y,
                        ScrollDelta::Pixels { y, .. } => y / 40.0,
                    },
                ) else {
                    return;
                };
                if lines.abs() >= 0.5 {
                    let kind = if lines > 0.0 {
                        MouseEventKind::ScrollUp
                    } else {
                        MouseEventKind::ScrollDown
                    };
                    self.deliver(context, &Event::Mouse(MouseEvent::new(kind, cell)));
                }
            }
            _ => {}
        }
    }

    /// Set the scene to measurement case `case` from the identity.
    fn enter_case(&mut self, case: usize) {
        let now = Instant::now();
        self.scene.handle(&key(KeyCode::Char('0')), now);
        for ch in CASES[case].1.chars() {
            self.scene.handle(&key(KeyCode::Char(ch)), now);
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
            if self.measure.is_some() {
                self.enter_case(0);
            }
        }
        if let Some(measure) = &self.measure {
            self.native = measure.native;
        }
        let capabilities = self.capabilities();
        let renderer = self.renderer.as_mut().expect("renderer created above");
        renderer.set_telemetry_enabled(self.measure.is_some());
        let [cw, ch] = renderer.cell_size();
        let size = metrics.physical_size;
        let area = Rect::new(
            0,
            0,
            (size.width as f32 / cw).clamp(1.0, 400.0) as u16,
            (size.height as f32 / ch).clamp(1.0, 200.0) as u16,
        );
        self.presentation.resize(area);
        // The frame authority prepares for what this presenter declares it draws.
        self.presentation.set_picture_capabilities(capabilities);
        let start = Instant::now();
        let scene = &mut self.scene;
        let prepared = self
            .presentation
            .prepare(Damage::Full, |cx| scene.render(cx, area));
        let paint_ns = start.elapsed().as_nanos() as u64;
        let output = self
            .presentation
            .present_prepared(prepared, |prepared, _| renderer.present(prepared));
        let report = match output {
            Ok(report) => report,
            Err(RenderError::Surface(reason)) if self.startup_retries < 40 => {
                // The window may not be drawable yet (occluded at startup): try again.
                self.startup_retries += 1;
                eprintln!("surface not ready ({reason}); retrying");
                context.request_redraw_at(Instant::now() + Duration::from_millis(50));
                return Ok(());
            }
            Err(error) => return Err(application_error(error)),
        };
        if let (Some(measure), Some(report)) = (&mut self.measure, report) {
            let telemetry = report.telemetry.unwrap_or_default();
            measure.frame += 1;
            if measure.frame > WARMUP {
                measure.paint_ns.push(paint_ns);
                measure.texture_renders += telemetry.native_texture_renders;
                measure.render_ns.push(
                    telemetry
                        .total_ns
                        .saturating_sub(telemetry.surface_acquire_ns)
                        .saturating_sub(telemetry.present_call_ns),
                );
            }
            if measure.paint_ns.len() == FRAMES {
                let median = |values: &mut Vec<u64>| {
                    values.sort_unstable();
                    values[values.len() / 2] as f64 / 1e6
                };
                let (paint, render) = (
                    median(&mut measure.paint_ns),
                    median(&mut measure.render_ns),
                );
                println!(
                    "{},{},{area_w}x{area_h},{paint:.3},{render:.3},{:.3},{}",
                    CASES[measure.case].0,
                    if measure.native {
                        "native"
                    } else {
                        "resampled"
                    },
                    paint + render,
                    measure.texture_renders,
                    area_w = area.width,
                    area_h = area.height,
                );
                measure.paint_ns.clear();
                measure.render_ns.clear();
                measure.texture_renders = 0;
                measure.frame = 0;
                if measure.native {
                    measure.native = false;
                } else {
                    measure.native = true;
                    measure.case += 1;
                    if measure.case == CASES.len() {
                        context.exit();
                        return Ok(());
                    }
                    let case = measure.case;
                    self.enter_case(case);
                }
            }
            context.request_redraw();
            return Ok(());
        }
        let title = format!(
            "bterm native pictures: {} (n toggles)",
            if self.native {
                "native"
            } else {
                "resampled cells"
            }
        );
        context.set_title(&title);
        if let Some(next) = self.scene.frame(Instant::now()) {
            context.request_redraw_at(next);
        }
        Ok(())
    }
}

impl WindowApplication for Showcase {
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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let measure = std::env::args().skip(1).any(|arg| arg == "--measure");
    if measure {
        println!("case,mode,cells,paint_ms,render_ms,frame_ms,texture_renders");
    }
    bterm_native_platform::run(
        WindowOptions {
            title: "bterm native pictures".into(),
            ..WindowOptions::default()
        },
        Showcase::new(measure),
    )?;
    Ok(())
}
