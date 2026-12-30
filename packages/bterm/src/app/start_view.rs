//! The start screen in the window, from the first frame until the session's own.

use std::time::{Duration, Instant};

use bmux_frontend_runtime::input::InputEvent;
use bmux_start_screen::{Input, Outcome, StartScreen};
use bmux_tui::{
    damage::Damage, geometry::Rect, gpu_layer::GpuLayer, image::ImageKey,
    presentation::PresentationState,
};
use bterm_native_platform::WindowMetrics;
use bterm_native_renderer::{NativeRenderer, RenderError};
use bterm_start_scenes::{Gesture, Scenes, Space};

use super::start::Decision;

/// How long the last picture stays while the session's first frame is not there yet, before the
/// window says what it waits for.
const PATIENCE: Duration = Duration::from_millis(1500);
/// How long a window without focus still moves after something happened.
const SETTLES: Duration = Duration::from_secs(4);

pub(super) struct StartView {
    screen: StartScreen,
    presentation: PresentationState,
    /// Made for the GPU context of the renderer there is, again for a new one.
    drawing: Option<(bmux_tui::gpu_layer::GpuContextToken, Scenes)>,
    last: Option<Instant>,
    /// When something happened last.
    stirred: Instant,
    decided: bool,
    arrived: Option<Instant>,
    /// Whether the arrival was seen before.
    short: bool,
}

impl StartView {
    pub(super) fn new(screen: StartScreen, short: bool, now: Instant) -> Self {
        Self {
            screen,
            presentation: PresentationState::new(Rect::new(0, 0, 1, 1)),
            drawing: None,
            last: None,
            stirred: now,
            decided: false,
            arrived: None,
            short,
        }
    }

    /// Whether the session, with its first frame `ready` or not, may take over.
    pub(super) fn done(&self, ready: bool, now: Instant) -> bool {
        self.arrived
            .is_some_and(|arrived| ready || now >= arrived + PATIENCE)
    }

    pub(super) fn input(&mut self, input: &InputEvent, now: Instant) -> Option<Decision> {
        self.stirred = now;
        if self.decided {
            return None;
        }
        let (_, scenes) = self.drawing.as_mut()?;
        let outcome = scenes.gesture(Gesture::of(input)?, &mut self.screen)?;
        Some(self.decide(outcome))
    }

    pub(super) const fn stir(&mut self, now: Instant) {
        self.stirred = now;
    }

    fn decide(&mut self, outcome: Outcome) -> Decision {
        self.decided = true;
        Decision {
            outcome,
            scene: self.screen.scene(),
        }
    }

    /// Whether another picture follows this one by itself.
    pub(super) fn moves(&self, focused: bool, now: Instant) -> bool {
        focused || self.decided || now < self.stirred + SETTLES
    }

    /// Draw the next picture. Where the window's GPU cannot, go on as Enter would.
    ///
    /// # Errors
    /// The renderer cannot show it.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // sizes of windows
    pub(super) fn draw(
        &mut self,
        renderer: &mut NativeRenderer,
        metrics: WindowMetrics,
        now: Instant,
    ) -> Result<Option<Decision>, RenderError> {
        let capabilities = renderer.picture_capabilities();
        let Some(token) = capabilities.shared_gpu else {
            self.arrived.get_or_insert(now);
            if self.decided {
                return Ok(None);
            }
            let outcome = self.screen.handle(Input::Accept);
            return Ok(outcome.map(|outcome| self.decide(outcome)));
        };
        if self
            .drawing
            .as_ref()
            .is_none_or(|(made_for, _)| *made_for != token)
        {
            let short = self.short || self.drawing.is_some();
            self.drawing = Some((token, Scenes::new(renderer.context(), short)));
        }
        let Some((_, scenes)) = &mut self.drawing else {
            return Ok(None);
        };
        // After a pause it goes on where it was.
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
        if scenes.arrived() {
            self.arrived.get_or_insert(now);
        }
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
        self.presentation
            .present_prepared(prepared, |prepared, _| renderer.present(prepared))
            .map(|_| None)
    }
}
