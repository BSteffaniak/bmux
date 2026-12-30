//! The start screen in a window of its own. Going into a session shows it, and Esc begins again.

use std::sync::Arc;
use std::time::Instant;

use bmux_start_screen::StartScreen;
use bmux_tui::{
    damage::Damage, geometry::Rect, gpu_layer::GpuLayer, image::ImageKey,
    presentation::PresentationState,
};
use bterm_native_platform::{
    LogicalSize, PlatformError, PlatformEvent, WindowApplication, WindowContext, WindowOptions,
    input::{InputEvent, KeyPhase, LogicalKey, NamedKey, PointerButton, ScrollDelta},
};
use bterm_native_renderer::{NativeRenderer, RenderError, RendererOptions};
use bterm_start_scenes::{Gesture, Scenes, Space};

fn failed(error: impl std::fmt::Display) -> PlatformError {
    PlatformError::Application(error.to_string())
}

struct Window {
    screen: StartScreen,
    presentation: PresentationState,
    drawing: Option<(NativeRenderer, Scenes)>,
    last: Option<Instant>,
    short: bool,
}

impl Window {
    fn begin_again(&mut self) {
        self.screen = crate::sessions::screen(self.screen.scene());
        if let Some((renderer, scenes)) = &mut self.drawing {
            *scenes = Scenes::new(renderer.context(), self.short);
        }
        self.last = None;
    }

    fn gesture(&mut self, gesture: Gesture) {
        let Some((_, scenes)) = &mut self.drawing else {
            return;
        };
        if scenes.arrived() {
            if gesture == Gesture::Escape {
                self.begin_again();
            }
            return;
        }
        if let Some(outcome) = scenes.gesture(gesture, &mut self.screen) {
            println!("{outcome:?}");
        }
    }

    fn input(&mut self, input: InputEvent) {
        let gesture = match input {
            InputEvent::Key(key) => {
                let held = key.phase != KeyPhase::Release;
                match &key.logical {
                    LogicalKey::Named(NamedKey::Space) => Gesture::Space(held),
                    _ if !held => return,
                    LogicalKey::Named(NamedKey::Left) => Gesture::Left,
                    LogicalKey::Named(NamedKey::Right) => Gesture::Right,
                    LogicalKey::Named(NamedKey::Up) => Gesture::Up,
                    LogicalKey::Named(NamedKey::Down) => Gesture::Down,
                    LogicalKey::Named(NamedKey::Enter) => Gesture::Enter,
                    LogicalKey::Named(NamedKey::Escape) => Gesture::Escape,
                    LogicalKey::Named(NamedKey::Tab) => Gesture::Tab,
                    LogicalKey::Named(NamedKey::Backspace) => Gesture::Backspace,
                    LogicalKey::Character(text)
                        if !key.modifiers.control && !key.modifiers.super_key =>
                    {
                        Gesture::Text(text.to_string())
                    }
                    _ => return,
                }
            }
            InputEvent::PointerMoved { position } => {
                Gesture::Moved([position.x as f32, position.y as f32])
            }
            InputEvent::PointerButton {
                button: PointerButton::Left,
                phase,
                ..
            } => match phase {
                KeyPhase::Press => Gesture::Pressed,
                _ => Gesture::Released,
            },
            InputEvent::Scroll { delta, .. } => Gesture::Scrolled(match delta {
                ScrollDelta::Lines { x, y } => [-x as f32, -y as f32],
                ScrollDelta::Pixels { x, y } => [-x as f32 / 90.0, -y as f32 / 90.0],
            }),
            _ => return,
        };
        self.gesture(gesture);
    }

    fn frame(&mut self, context: &mut WindowContext<'_>) -> Result<(), PlatformError> {
        let metrics = context.metrics();
        if metrics.physical_size.is_empty() {
            return Ok(());
        }
        if self.drawing.is_none() {
            let renderer = switchy_async::owned::block_on(NativeRenderer::new(
                Arc::new(context.surface_target()),
                RendererOptions {
                    size: metrics.physical_size,
                    scale_factor: metrics.scale_factor as f32,
                    ..RendererOptions::default()
                },
            ))
            .map_err(failed)?;
            let scenes = Scenes::new(renderer.context(), self.short);
            self.drawing = Some((renderer, scenes));
        }
        let (renderer, scenes) = self.drawing.as_mut().expect("made above");
        let now = Instant::now();
        let seconds = self
            .last
            .map_or(0.0, |last| (now - last).as_secs_f32().min(0.1));
        self.last = Some(now);
        let size = metrics.physical_size;
        let [cw, ch] = renderer.cell_size();
        // Cells that cover the window, the last ones partly outside.
        let area = Rect::new(
            0,
            0,
            (size.width as f32 / cw).ceil() as u16,
            (size.height as f32 / ch).ceil() as u16,
        );
        let space = Space {
            size: [
                (f32::from(area.width) * cw).round() as u32,
                (f32::from(area.height) * ch).round() as u32,
            ],
            scale: metrics.scale_factor as f32,
        };
        let shown = scenes.draw(seconds, &self.screen, space);
        let capabilities = renderer.picture_capabilities();
        let token = capabilities.shared_gpu.ok_or_else(|| failed("no GPU"))?;
        self.presentation.resize(area);
        self.presentation.set_picture_capabilities(capabilities);
        let prepared = self.presentation.prepare(Damage::Full, |cx| {
            cx.push_gpu_layer(GpuLayer {
                context: token,
                key: ImageKey::new("start-screen"),
                generation: shown.generation,
                source: shown,
                destination: area,
                clip: area,
                z: 0,
                fallback: None,
            });
        });
        match self
            .presentation
            .present_prepared(prepared, |prepared, _| renderer.present(prepared))
        {
            Ok(_) | Err(RenderError::Covered | RenderError::Surface(_)) => {}
            Err(error) => return Err(failed(error)),
        }
        if let Some(error) = scenes.context().take_error() {
            return Err(failed(error));
        }
        context.request_redraw();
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
                if let Some((renderer, _)) = &mut self.drawing {
                    renderer.resize(metrics.physical_size);
                    renderer
                        .set_scale_factor(metrics.scale_factor as f32)
                        .map_err(failed)?;
                }
                context.request_redraw();
            }
            PlatformEvent::Input(input) => self.input(input),
            PlatformEvent::CloseRequested => context.exit(),
            _ => {}
        }
        Ok(())
    }
}

pub fn open(scene: usize, short: bool) -> Result<(), Box<dyn std::error::Error>> {
    let options = WindowOptions {
        title: "bterm".into(),
        initial_size: LogicalSize {
            width: 1280.0,
            height: 800.0,
        },
        ..WindowOptions::default()
    };
    bterm_native_platform::run(
        options,
        Window {
            screen: crate::sessions::screen(scene),
            presentation: PresentationState::new(Rect::new(0, 0, 1, 1)),
            drawing: None,
            last: None,
            short,
        },
    )?;
    Ok(())
}
