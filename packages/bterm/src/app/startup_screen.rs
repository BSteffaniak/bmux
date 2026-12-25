//! What the window shows until the attachment's first frame: its background at once, and, when
//! a start takes long enough to wonder about, what it is waiting for.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use bmux_tui::{
    damage::Damage,
    geometry::Rect,
    paint::LocalRect,
    presentation::{PreparedPresentation, PresentationState},
    style::{Modifier, Style},
    text::Line,
    text_width::display_width,
};

use super::{PresentationViewport, StartupPhase};

/// A start this quick shows nothing but the background, rather than text that flashes by.
const QUIET: Duration = Duration::from_millis(400);
/// A start this slow says why it may be.
const SLOW: Duration = Duration::from_secs(5);

/// The lines shown for a phase, `None` while a start is quick.
type Lines = Option<(&'static str, Option<&'static str>)>;

pub(super) struct StartupScreen {
    began: Instant,
    /// What was last shown, and where.
    shown: Option<(Lines, PresentationViewport)>,
}

impl StartupScreen {
    pub(super) const fn new(now: Instant) -> Self {
        Self {
            began: now,
            shown: None,
        }
    }

    /// The screen to show now, unless the window already shows it. `redraw` repeats it: the
    /// window system lost what was shown.
    pub(super) fn next(
        &mut self,
        phase: StartupPhase,
        viewport: PresentationViewport,
        now: Instant,
        redraw: bool,
    ) -> Option<Arc<PreparedPresentation>> {
        let lines = self.lines(phase, now);
        let wanted = Some((lines, viewport));
        if self.shown == wanted && !redraw {
            return None;
        }
        let area = Rect::new(0, 0, viewport.columns, viewport.rows);
        let screen = PresentationState::new(area).prepare(Damage::Full, |cx| {
            let Some((status, hint)) = lines else {
                return;
            };
            let middle = i64::from(viewport.rows / 2);
            let mut line = |row, text, style| {
                let width = u16::try_from(display_width(text)).unwrap_or(u16::MAX);
                let left = viewport.columns.saturating_sub(width) / 2;
                cx.write_line(
                    LocalRect::new(i32::from(left), row, viewport.columns - left, 1),
                    &Line::raw(text).patch_style(style),
                );
            };
            line(middle, status, Style::new());
            if let Some(hint) = hint {
                let dim = Style::new().add_modifier(Modifier::DIM);
                line(middle + 2, hint, dim);
            }
        })?;
        self.shown = wanted;
        Some(Arc::new(screen))
    }

    /// When the screen changes by itself: nothing else may wake the window then.
    pub(super) fn changes_at(&self, now: Instant) -> Option<Instant> {
        [QUIET, SLOW]
            .into_iter()
            .map(|after| self.began + after)
            .find(|at| *at > now)
    }

    fn lines(&self, phase: StartupPhase, now: Instant) -> Lines {
        let elapsed = now.saturating_duration_since(self.began);
        if elapsed < QUIET {
            return None;
        }
        let status = match phase {
            StartupPhase::Checking => "Checking Bterm's files…",
            StartupPhase::Connecting => "Starting BMUX…",
            StartupPhase::Attaching => "Opening the session…",
        };
        let first = "The first start of a new version takes longer.";
        let hint = elapsed >= SLOW && phase != StartupPhase::Attaching;
        Some((status, hint.then_some(first)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(screen: &PreparedPresentation) -> String {
        let buffer = screen.buffer();
        let area = buffer.area();
        let mut text = String::new();
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                let cell = buffer.get(bmux_tui::geometry::Point::new(x, y)).unwrap();
                text.push_str(cell.symbol.as_str());
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn the_screen_covers_the_window_and_changes_only_with_what_it_says() {
        let began = Instant::now();
        let mut screen = StartupScreen::new(began);
        let mut viewport = PresentationViewport {
            columns: 60,
            rows: 9,
            generation: 1,
        };
        let connecting = StartupPhase::Connecting;
        let blank = screen.next(connecting, viewport, began, false).unwrap();
        assert_eq!(blank.buffer().area(), Rect::new(0, 0, 60, 9));
        assert!(text(&blank).trim().is_empty());
        assert!(screen.next(connecting, viewport, began, false).is_none());
        assert!(screen.next(connecting, viewport, began, true).is_some());

        // It asks to be looked at again for each change that no event brings.
        let quiet = screen.changes_at(began).unwrap();
        assert_eq!(quiet, began + QUIET);
        let status = screen.next(connecting, viewport, quiet, false).unwrap();
        assert!(text(&status).contains("Starting BMUX…"));
        assert!(!text(&status).contains("first start"));
        let slow = screen.changes_at(quiet).unwrap();
        let hint = screen.next(connecting, viewport, slow, false).unwrap();
        assert!(text(&hint).contains("first start"));
        assert_eq!(screen.changes_at(slow), None);

        let opening = screen
            .next(StartupPhase::Attaching, viewport, slow, false)
            .unwrap();
        assert!(text(&opening).contains("Opening the session…"));

        // Any size of window gets a whole screen.
        for (columns, rows) in [(1, 1), (5, 2), (200, 3)] {
            viewport = PresentationViewport {
                columns,
                rows,
                generation: viewport.generation + 1,
            };
            let resized = screen.next(connecting, viewport, slow, false).unwrap();
            assert_eq!(resized.buffer().area(), Rect::new(0, 0, columns, rows));
        }
    }
}
