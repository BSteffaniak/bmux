//! The zoom control: a one-row slider `− ━━━●──┆───── + 100%` in a viewport's bottom-right
//! corner.
//!
//! The track maps log-zoom between the [`ZoomLimits`] linearly to its columns; the knob sits at
//! the current zoom, the track below it is filled, and an optional marker shows a zoom of note
//! (by default 0.75, where an item of the default size becomes reflowed). The layout exposes the
//! buttons' and the track's areas: [`ZoomControlLayout::hit`] maps a pointer cell to zooming out,
//! zooming in, or a zoom on the track.

use bmux_tui::geometry::{Point, Rect};
use bmux_tui::hit::{HitId, HitRegion};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::text::{Line, Span};

use super::camera::ZoomLimits;
use super::styles::ZoomControlStyles;

/// What a pointer cell on the zoom control does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ZoomControlHit {
    /// The `−` button.
    ZoomOut,
    /// The `+` button.
    ZoomIn,
    /// A track column: the zoom it stands for.
    Track(f64),
}

/// The zoom slider. See the [module docs](self).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZoomControl {
    /// The zoom range the track spans.
    pub limits: ZoomLimits,
    /// A zoom marked on the track (unless the knob or the filled track covers it).
    pub marker: Option<f64>,
    /// Track length in columns (at least 2).
    pub track: u16,
}

/// Glyphs: buttons, knob, filled track, marker, empty track.
const MINUS: &str = "− ";
const PLUS: &str = " +";
const KNOB: &str = "●";
const FILLED: &str = "━";
const MARKER: &str = "┆";
const TRACK: &str = "─";

impl ZoomControl {
    /// The default limits, a marker at 0.75 and a 14-column track.
    pub const DEFAULT: Self = Self {
        limits: ZoomLimits::DEFAULT,
        marker: Some(0.75),
        track: 14,
    };

    /// The control's line at `zoom`, styled, and the zoom percentage it shows.
    fn line(&self, zoom: f64, styles: &ZoomControlStyles) -> Line {
        let pct = format!("{:>4.0}%", zoom * 100.0);
        let track = u32::from(self.track.max(2));
        let frac = self.limits.fraction(zoom);
        // Clamped to the track.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let knob = (frac.clamp(0.0, 1.0) * f64::from(track - 1)).round() as u32;
        // A marker outside the limits saturates to the track's ends.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let marker = self
            .marker
            .map(|m| (self.limits.fraction(m) * f64::from(track - 1)).round() as u32);
        let mut spans = vec![Span::styled(MINUS, styles.buttons)];
        for k in 0..track {
            let (sym, style) = if k == knob {
                (KNOB, styles.knob)
            } else if k < knob {
                (FILLED, styles.filled)
            } else if Some(k) == marker {
                (MARKER, styles.marker)
            } else {
                (TRACK, styles.track)
            };
            spans.push(Span::styled(sym, style));
        }
        spans.push(Span::styled(PLUS, styles.buttons));
        spans.push(Span::styled(pct, styles.label));
        Line::from_spans(spans)
    }

    /// Where the control goes in `viewport` at `zoom`: its last row, one cell from the right
    /// edge. `None` when the viewport is not at least two cells wider than the control.
    #[must_use]
    pub fn layout(&self, viewport: Rect, zoom: f64) -> Option<ZoomControlLayout> {
        let line = self.line(zoom, &ZoomControlStyles::UNSTYLED);
        self.place(viewport, &line)
    }

    /// Paint the control at `zoom` in `viewport` (in the paint context's coordinates) and return
    /// its layout, or `None` (painting nothing) when it does not fit.
    pub fn paint(
        &self,
        cx: &mut PaintCx<'_, '_>,
        viewport: Rect,
        zoom: f64,
        styles: &ZoomControlStyles,
    ) -> Option<ZoomControlLayout> {
        let line = self.line(zoom, styles);
        let layout = self.place(viewport, &line)?;
        cx.write_line(LocalRect::terminal(layout.rect), &line);
        Some(layout)
    }

    fn place(&self, viewport: Rect, line: &Line) -> Option<ZoomControlLayout> {
        let w = u16::try_from(line.width()).unwrap_or(u16::MAX);
        if viewport.width <= w.saturating_add(2) || viewport.height == 0 {
            return None;
        }
        let rect = Rect::new(viewport.right() - w - 1, viewport.bottom() - 1, w, 1);
        let track = self.track.max(2);
        let button = 2;
        let minus = Rect::new(rect.x, rect.y, button, 1);
        let track_rect = Rect::new(rect.x + button, rect.y, track, 1);
        let plus = Rect::new(track_rect.right(), rect.y, button, 1);
        let label = Rect::new(plus.right(), rect.y, rect.right() - plus.right(), 1);
        Some(ZoomControlLayout {
            rect,
            minus,
            track: track_rect,
            plus,
            label,
            limits: self.limits,
        })
    }
}

impl Default for ZoomControl {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl ZoomControlStyles {
    /// No styles (for measuring).
    const UNSTYLED: Self = Self {
        buttons: bmux_tui::style::Style::new(),
        filled: bmux_tui::style::Style::new(),
        knob: bmux_tui::style::Style::new(),
        marker: bmux_tui::style::Style::new(),
        track: bmux_tui::style::Style::new(),
        label: bmux_tui::style::Style::new(),
    };
}

/// Where a [`ZoomControl`] was drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoomControlLayout {
    rect: Rect,
    minus: Rect,
    track: Rect,
    plus: Rect,
    label: Rect,
    limits: ZoomLimits,
}

impl ZoomControlLayout {
    /// The whole control.
    #[must_use]
    pub const fn rect(&self) -> Rect {
        self.rect
    }

    /// The `−` button.
    #[must_use]
    pub const fn zoom_out(&self) -> Rect {
        self.minus
    }

    /// The track.
    #[must_use]
    pub const fn track(&self) -> Rect {
        self.track
    }

    /// The `+` button.
    #[must_use]
    pub const fn zoom_in(&self) -> Rect {
        self.plus
    }

    /// The zoom percentage.
    #[must_use]
    pub const fn label(&self) -> Rect {
        self.label
    }

    /// A hit region covering the control, for routing pointer input to it.
    #[must_use]
    pub fn hit_region(&self, id: impl Into<HitId>) -> HitRegion {
        HitRegion::new(id, self.rect)
    }

    /// The zoom a track column stands for: its column's share of the track in log-zoom.
    #[must_use]
    pub fn track_zoom(&self, column: u16) -> f64 {
        let last = self.track.width.saturating_sub(1).max(1);
        let k = column.saturating_sub(self.track.x).min(last);
        self.limits.at_fraction(f64::from(k) / f64::from(last))
    }

    /// What a pointer at cell `(x, y)` does, if it is on a button or the track.
    #[must_use]
    pub fn hit(&self, x: u16, y: u16) -> Option<ZoomControlHit> {
        let point = Point::new(x, y);
        if self.minus.contains(point) {
            Some(ZoomControlHit::ZoomOut)
        } else if self.plus.contains(point) {
            Some(ZoomControlHit::ZoomIn)
        } else if self.track.contains(point) {
            Some(ZoomControlHit::Track(self.track_zoom(x)))
        } else {
            None
        }
    }
}
