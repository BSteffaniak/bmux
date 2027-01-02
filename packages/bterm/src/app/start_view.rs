//! The start screen in the window, from the first frame until the session's own.

use std::time::{Duration, Instant};

use bmux_frontend_runtime::input::InputEvent;
use bmux_start_screen::{Card, Input, Outcome, SessionState, StartScreen};
use bmux_tui::{
    damage::Damage,
    geometry::Rect,
    gpu_layer::GpuLayer,
    image::ImageKey,
    paint::LocalRect,
    presentation::PresentationState,
    semantic::{SemanticAccessibility, SemanticAction, SemanticRegion, SemanticScene},
};
use bterm_native_platform::WindowMetrics;
use bterm_native_renderer::{NativeRenderer, RenderError};
use bterm_start_scenes::{Gesture, Scenes, Space, Spot};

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
    /// Whether nothing moves, for people who want no motion.
    still: bool,
    /// What assistive technology is told of the last picture.
    told: SemanticScene,
    /// Whether that is still to be said.
    untold: bool,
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
            still: false,
            told: SemanticScene::new(),
            untold: false,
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

    /// Do what assistive technology asks of the region `id`.
    pub(super) fn press(&mut self, id: &str, now: Instant) -> Option<Decision> {
        self.stirred = now;
        if self.decided {
            return None;
        }
        let (_, scenes) = self.drawing.as_mut()?;
        let mut spots = scenes.spots().iter().map(|(spot, _)| *spot);
        let spot = spots.find(|spot| region_id(*spot) == id)?;
        let outcome = scenes.press(spot, &mut self.screen)?;
        Some(self.decide(outcome))
    }

    /// What there is to tell assistive technology, once.
    pub(super) fn news(&mut self) -> Option<&SemanticScene> {
        let news = std::mem::take(&mut self.untold);
        news.then_some(&self.told)
    }

    /// Assistive technology forgot what it was told of this window.
    pub(super) fn tell_again(&mut self) {
        self.untold = !self.told.regions().is_empty();
    }

    /// Whether another picture follows this one by itself.
    pub(super) fn moves(&self, focused: bool, now: Instant) -> bool {
        let coming = self
            .drawing
            .as_ref()
            .is_some_and(|(_, scenes)| scenes.pending());
        if self.still {
            return self.decided || coming;
        }
        focused || self.decided || coming || now < self.stirred + SETTLES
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
        still: bool,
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
        self.still = still;
        scenes.hold_still(still);
        // After a pause it goes on where it was. The way into a session takes its time and no
        // more, also in a covered window, which gets few pictures.
        let most = if self.decided { 2.0 } else { 0.1 };
        let seconds = self
            .last
            .map_or(0.0, |last| (now - last).as_secs_f32().min(most));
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
        let regions: Vec<_> = told_of(scenes.spots())
            .map(|(spot, place)| region(spot, &self.screen, cells(place, [cw, ch], area)))
            .collect();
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
            for region in regions {
                cx.push_semantic_in(LocalRect::terminal(region.area), region);
            }
        });
        self.presentation
            .present_prepared(prepared, |prepared, _| {
                if *prepared.semantics() != self.told {
                    self.told = prepared.semantics().clone();
                    self.untold = true;
                }
                renderer.present(prepared)
            })
            .map(|_| None)
    }
}

fn region_id(spot: Spot) -> String {
    match spot {
        Spot::Card(at) => format!("start.card.{at}"),
        Spot::Accept => "start.accept".into(),
        Spot::Always => "start.always".into(),
    }
}

/// Each of `spots` once. A scene may show the same thing in two places, a star and what it is
/// opened to; the later one is in front.
fn told_of(spots: &[(Spot, [f32; 4])]) -> impl Iterator<Item = (Spot, [f32; 4])> + '_ {
    let again = |at: usize, spot| spots[at + 1..].iter().any(|(other, _)| *other == spot);
    let each = spots.iter().copied().enumerate();
    each.filter(move |(at, (spot, _))| !again(*at, *spot))
        .map(|(_, told)| told)
}

/// The cells under a place given by its middle and size.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // places in a window
fn cells([x, y, width, height]: [f32; 4], [cw, ch]: [f32; 2], area: Rect) -> Rect {
    let left = ((x - width / 2.0) / cw).max(0.0) as u16;
    let top = ((y - height / 2.0) / ch).max(0.0) as u16;
    let wide = ((width / cw).ceil() as u16).max(1);
    let tall = ((height / ch).ceil() as u16).max(1);
    Rect::new(left, top, wide, tall).intersection(area)
}

/// What assistive technology says about `spot`.
fn region(spot: Spot, screen: &StartScreen, area: Rect) -> SemanticRegion {
    let mut told = SemanticAccessibility {
        actions: vec![SemanticAction::Focus, SemanticAction::Activate],
        ..SemanticAccessibility::default()
    };
    let role = match spot {
        Spot::Card(at) => {
            told.selected = Some(at == screen.selected());
            told.focused = at == screen.selected();
            match screen.cards().nth(at) {
                Some(Card::Session(session)) => {
                    told.label = Some(session.name.clone());
                    let state = match session.state {
                        SessionState::Running => "running",
                        SessionState::Saved => "saved",
                    };
                    let programs = session.programs().join(", ");
                    let extent = session.extent();
                    let parts = [state, &session.place, &extent, &programs, &session.used];
                    let parts: Vec<_> = parts.into_iter().filter(|part| !part.is_empty()).collect();
                    told.description = Some(parts.join(", "));
                }
                _ => told.label = Some("New session".into()),
            }
            "tab"
        }
        Spot::Accept => {
            told.label = Some(screen.told().accept.into());
            told.description = screen.notice().map(str::to_owned);
            "button"
        }
        Spot::Always => {
            told.label = Some("Always do this".into());
            told.selected = Some(screen.always());
            "button"
        }
    };
    let mut region = SemanticRegion::new(region_id(spot), area, role);
    region.accessibility = Some(told);
    region
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_reader_hears_which_session_is_chosen_and_what_it_is() {
        let session = bmux_start_screen::Session {
            id: "1".into(),
            name: "work".into(),
            place: "~/work".into(),
            state: SessionState::Saved,
            used: String::new(),
            activity: 0.0,
            tabs: Vec::new(),
            moves: None,
        };
        let screen = StartScreen::new(vec![session]);
        let area = Rect::new(1, 2, 3, 4);
        let card = region(Spot::Card(0), &screen, area).accessibility.unwrap();
        assert_eq!(card.label.as_deref(), Some("work"));
        assert_eq!(card.description.as_deref(), Some("saved, ~/work"));
        assert!(card.focused);
        let fresh = region(Spot::Card(1), &screen, area).accessibility.unwrap();
        assert_eq!(fresh.selected, Some(false));
        let accept = region(Spot::Accept, &screen, area).accessibility.unwrap();
        assert_eq!(accept.label.as_deref(), Some("Bring back"));
    }

    #[test]
    fn what_a_scene_shows_twice_is_told_once_where_it_is_in_front() {
        let spots = [
            (Spot::Card(0), [1.0; 4]),
            (Spot::Card(1), [2.0; 4]),
            (Spot::Card(0), [3.0; 4]),
        ];
        let told: Vec<_> = told_of(&spots).collect();
        assert_eq!(told, [spots[1], spots[2]]);
    }

    #[test]
    fn places_become_the_cells_they_cover_within_the_window() {
        let area = Rect::new(0, 0, 20, 10);
        let place = cells([50.0, 40.0, 40.0, 40.0], [10.0, 20.0], area);
        assert_eq!(place, Rect::new(3, 1, 4, 2));
        let outside = cells([190.0, 40.0, 100.0, 40.0], [10.0, 20.0], area);
        assert_eq!(outside.right(), 20);
    }
}
