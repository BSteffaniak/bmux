//! Zones: grouped areas of a plane, drawn as tinted bands behind items, with map-like labels.
//!
//! A [`Zone`] is a nested group of items given as the spans its items cover in each layer
//! (a column flowing horizontally, a row flowing vertically), the shape `bmux_arrange`'s regions
//! have: its nesting depth (0 for an outermost zone), the index of its outermost zone (for its
//! hue), its label, its spans in flow order, how many items it holds, and, for a zone laid out
//! in a flow of its own, that flow ([`Zone::flow`]). Zones are drawn in the order given
//! (`bmux_arrange` lists them by depth, then path).
//!
//! # Bands
//!
//! Each span is filled with the zone's band colour, `mix(canvas, hue, alpha)`, padded on every
//! side; consecutive spans of one zone in neighbouring layers (no more than
//! [`ZoneConfig::bridge_gap`] apart along the flow) are bridged over their common extent across
//! the flow, so a zone reads as one shape.
//!
//! - Outermost zones (depth 0) are drawn only when there are several, at alpha 0.07, padded
//!   1.5 world units.
//! - Inner zones (depth 1 and deeper) appear from [`ZoneConfig::inner_zoom`], padded 0.7.
//!   Neighbouring inner zones alternate alpha 0.16 and 0.11 (counting every inner zone in
//!   order, drawn or not) so their edges show, and their alpha fades in over the zoom range
//!   `inner_zoom..2 × inner_zoom`, never below 35%.
//!
//! The hue is [`PlanePalette::zone_hue`] of the zone's outermost index.
//!
//! Where the band colour cannot be blended (a [`Color::Default`] canvas, as under a
//! terminal-default theme), a band is a stipple of `·` in the hue over blank cells instead:
//! outermost bands on every fourth column of every other row; inner bands, which lie over
//! them, on every other column of every other row (twice as dense), offset by a column on odd
//! inner indices so neighbouring inner zones still read apart. The stipple is anchored to the
//! screen cells, and sets only a foreground, so nothing drawn over it inherits a modifier.
//!
//! [`Color::Default`]: bmux_tui::style::Color::Default
//!
//! # Labels
//!
//! Zone labels claim cells of the frame's [`Occupancy`] before point labels, outermost zones
//! first, then larger zones (by item count):
//!
//! - Outermost zones are labelled while zoomed out below
//!   [`ZoneConfig::outer_label_max_zoom`], when there are several and the zone's tallest span
//!   is at least two rows tall on screen: ` name ` centred over that span, half a row below
//!   its top (or the viewport's top), in `mix(hue, text, .15)` on `mix(canvas, hue, .22)`,
//!   bold, over items but never over labels ([`Claim::OverItems`]).
//! - Inner zones are labelled from `inner_zoom` just above their first span (`1 + 0.7 × zoom`
//!   rows above its top), left-aligned with it, trying the name cut to 40, 20 and 12 columns
//!   in turn, in `mix(hue, muted, .35)`, italic, with [`PlaneCues::muted`], in free cells only.
//!
//! [`Occupancy`]: super::labels::Occupancy
//! [`PlaneCues::muted`]: super::PlaneCues::muted

use std::borrow::Cow;

use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text_width::display_width;

use super::connectors::{ConnectorFlow, WorldToScreen};
use super::geometry::WorldBounds;
use super::items::{cell, ellipsize, floor_cell, screen_i32};
use super::labels::{Claim, Occupancy, put_str};
use super::styles::{PlanePalette, blend, tint};

/// A zone of a plane. See the [module docs](self).
#[derive(Debug, Clone, PartialEq)]
pub struct Zone<'a> {
    /// Nesting depth: 0 for an outermost zone.
    pub depth: usize,
    /// Index of its outermost zone among the outermost zones (for its hue).
    pub outer: usize,
    /// Its label.
    pub label: Cow<'a, str>,
    /// One rectangle per layer it has items in, in flow order (world coordinates).
    pub spans: Vec<WorldBounds>,
    /// How many items it holds (larger zones are labelled first).
    pub count: usize,
    /// The flow its spans follow when it differs from the plane's (a zone laid out in a flow
    /// of its own, or inside one); `None` follows the plane's.
    pub flow: Option<ConnectorFlow>,
}

impl<'a> Zone<'a> {
    /// A zone at `depth` inside outermost zone `outer`, labelled `label`, over `spans`, in the
    /// plane's flow.
    #[must_use]
    pub fn new(
        depth: usize,
        outer: usize,
        label: impl Into<Cow<'a, str>>,
        spans: Vec<WorldBounds>,
        count: usize,
    ) -> Self {
        Self {
            depth,
            outer,
            label: label.into(),
            spans,
            count,
            flow: None,
        }
    }

    /// Return this zone with its spans in `flow` (`None`: the plane's).
    #[must_use]
    pub const fn flowing(mut self, flow: Option<ConnectorFlow>) -> Self {
        self.flow = flow;
        self
    }

    /// The span longest across the flow (where an outer label reads best): the tallest flowing
    /// horizontally, the widest flowing vertically; the last of equals. Default bounds when
    /// there are no spans.
    #[must_use]
    pub fn main_span(&self, flow: ConnectorFlow) -> WorldBounds {
        let across = |b: &WorldBounds| {
            if flow.is_horizontal() {
                b.height()
            } else {
                b.width()
            }
        };
        self.spans
            .iter()
            .copied()
            .max_by(|a, b| across(a).total_cmp(&across(b)))
            .unwrap_or_default()
    }
}

/// When zones and their labels appear. See the [module docs](self).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZoneConfig {
    /// Largest gap along the flow between consecutive spans that are bridged: the layout's
    /// gap between layers.
    pub bridge_gap: f64,
    /// Zoom from which inner zones and their labels appear (bands fade in up to twice this).
    pub inner_zoom: f64,
    /// Outermost zones are labelled below this zoom.
    pub outer_label_max_zoom: f64,
}

impl ZoneConfig {
    /// Bridging spans up to 14 world units apart (`bmux_arrange`'s and bdag's layer gap),
    /// inner zones from zoom 0.1, outer labels below zoom 0.35.
    pub const DEFAULT: Self = Self {
        bridge_gap: 14.0,
        inner_zoom: 0.1,
        outer_label_max_zoom: 0.35,
    };
}

impl Default for ZoneConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Alpha and padding of outermost bands.
const OUTER_BAND: (f64, f64) = (0.07, 1.5);
/// Alphas of inner bands (even, odd index) and their padding.
const INNER_BANDS: (f64, f64, f64) = (0.11, 0.16, 0.7);
/// The smallest share of an inner band's alpha while it fades in.
const INNER_FADE_FLOOR: f64 = 0.35;
/// Widths an inner zone's label is cut to, tried in order.
const INNER_LABEL_WIDTHS: [usize; 3] = [40, 20, 12];

/// How a band's cells are drawn.
#[derive(Debug, Clone, Copy)]
enum Band {
    /// Blank cells with the band's background.
    Tint(Style),
    /// `·` in `style` on the cells `pattern` dots, blank cells elsewhere (when the band colour
    /// cannot be blended).
    Stipple { style: Style, pattern: Stipple },
}

/// Which cells a stipple band dots. See the [module docs](self#bands).
#[derive(Debug, Clone, Copy)]
enum Stipple {
    Outer,
    InnerEven,
    InnerOdd,
}

impl Stipple {
    /// Whether screen cell `(x, y)` carries a dot.
    const fn dots(self, x: i64, y: i64) -> bool {
        match self {
            Self::Outer => x.rem_euclid(4) == 0 && y.rem_euclid(2) == 0,
            Self::InnerEven => x.rem_euclid(2) == 0 && y.rem_euclid(2) == 0,
            Self::InnerOdd => x.rem_euclid(2) == 1 && y.rem_euclid(2) == 0,
        }
    }
}

/// Draws zones through a projection over a viewport: their bands ([`Self::bands`], behind
/// everything) and their labels ([`Self::labels`], claiming cells of the frame's
/// [`Occupancy`]). See the [module docs](self).
#[derive(Debug, Clone, Copy)]
pub struct ZonePainter<'a, P: WorldToScreen + ?Sized> {
    /// World to screen.
    pub projection: &'a P,
    /// The colours.
    pub palette: &'a PlanePalette,
    /// When zones and their labels appear.
    pub config: &'a ZoneConfig,
    /// Which way connectors flow (consecutive spans bridge along it).
    pub flow: ConnectorFlow,
    /// The viewport: bands and labels are clipped to it.
    pub viewport: Rect,
    /// The camera's zoom.
    pub zoom: f64,
}

impl<P: WorldToScreen + ?Sized> ZonePainter<'_, P> {
    /// Paint the bands of `zones`.
    pub fn bands(&self, cx: &mut PaintCx<'_, '_>, zones: &[Zone<'_>]) {
        let zoom = self.zoom;
        let inner_zoom = self.config.inner_zoom;
        let outer = zones.iter().filter(|z| z.depth == 0).count();
        let mut inner_index = 0_usize;
        for zone in zones {
            let (alpha, pad) = if zone.depth == 0 {
                if outer <= 1 {
                    continue;
                }
                OUTER_BAND
            } else {
                inner_index += 1;
                if zoom < inner_zoom {
                    continue;
                }
                let alpha = if inner_index.is_multiple_of(2) {
                    INNER_BANDS.0
                } else {
                    INNER_BANDS.1
                };
                // Fade inner bands in over a small zoom range.
                let fade = ((zoom - inner_zoom) / inner_zoom)
                    .clamp(0.0, 1.0)
                    .max(INNER_FADE_FLOOR);
                (alpha * fade, INNER_BANDS.2)
            };
            let hue = self.palette.zone_hue(zone.outer);
            let stipple = || Band::Stipple {
                // Only a foreground: what is drawn over a dot patches its style.
                style: Style::new().fg(hue),
                pattern: if zone.depth == 0 {
                    Stipple::Outer
                } else if inner_index.is_multiple_of(2) {
                    Stipple::InnerEven
                } else {
                    Stipple::InnerOdd
                },
            };
            let band = tint(self.palette.canvas, hue, alpha)
                .map_or_else(stipple, |band| Band::Tint(Style::new().bg(band)));
            for (k, span) in zone.spans.iter().enumerate() {
                self.fill(
                    cx,
                    band,
                    (span.min_x - pad, span.min_y - pad),
                    (span.max_x + pad, span.max_y + pad),
                );
                let Some(next) = zone.spans.get(k + 1) else {
                    continue;
                };
                let flow = zone.flow.unwrap_or(self.flow);
                // Against the axis, the next span in flow order lies before this one.
                let (span, next) = if flow.is_reversed() {
                    (next, span)
                } else {
                    (span, next)
                };
                if flow.is_horizontal() {
                    let adjacent = next.min_x - span.max_x <= self.config.bridge_gap + 1e-6;
                    let (top, bottom) = (span.min_y.max(next.min_y), span.max_y.min(next.max_y));
                    if adjacent && top < bottom {
                        self.fill(
                            cx,
                            band,
                            (span.max_x + pad, top),
                            (next.min_x - pad, bottom),
                        );
                    }
                } else {
                    let adjacent = next.min_y - span.max_y <= self.config.bridge_gap + 1e-6;
                    let (left, right) = (span.min_x.max(next.min_x), span.max_x.min(next.max_x));
                    if adjacent && left < right {
                        self.fill(
                            cx,
                            band,
                            (left, span.max_y + pad),
                            (right, next.min_y - pad),
                        );
                    }
                }
            }
        }
    }

    /// Fill the cells between world points `a` and `b` (rounded to the nearest cell
    /// boundaries), clipped to the viewport.
    fn fill(&self, cx: &mut PaintCx<'_, '_>, band: Band, a: (f64, f64), b: (f64, f64)) {
        let v = self.viewport;
        let (sx0, sy0) = self.projection.to_screen(a.0, a.1);
        let (sx1, sy1) = self.projection.to_screen(b.0, b.1);
        let (x0, y0, x1, y1) = (
            cell(sx0).max(i64::from(v.x)),
            cell(sy0).max(i64::from(v.y)),
            cell(sx1).min(i64::from(v.right())),
            cell(sy1).min(i64::from(v.bottom())),
        );
        for y in y0..y1 {
            for x in x0..x1 {
                let (symbol, style) = match band {
                    Band::Tint(style) => (" ", style),
                    Band::Stipple { style, pattern } if pattern.dots(x, y) => ("·", style),
                    Band::Stipple { .. } => (" ", Style::new()),
                };
                cx.set_cell(screen_i32(x), y, symbol, style);
            }
        }
    }

    /// Paint the labels of `zones`, claiming cells of `occupancy` (which covers the viewport).
    pub fn labels(&self, cx: &mut PaintCx<'_, '_>, zones: &[Zone<'_>], occupancy: &mut Occupancy) {
        let zoom = self.zoom;
        let v = self.viewport;
        let p = self.palette;
        let outer = zones.iter().filter(|z| z.depth == 0).count();
        let mut shown: Vec<&Zone<'_>> = zones
            .iter()
            .filter(|z| {
                if z.depth == 0 {
                    outer > 1 && zoom < self.config.outer_label_max_zoom
                } else {
                    zoom >= self.config.inner_zoom
                }
            })
            .collect();
        // Outermost zones first, then bigger zones.
        shown.sort_by_key(|z| (z.depth, std::cmp::Reverse(z.count)));
        for zone in shown {
            let span = if zone.depth == 0 {
                zone.main_span(zone.flow.unwrap_or(self.flow))
            } else {
                // Inner zones label their first span, just above it.
                zone.spans.first().copied().unwrap_or_default()
            };
            let (sx0, sy0) = self.projection.to_screen(span.min_x, span.min_y);
            let (sx1, sy1) = self.projection.to_screen(span.max_x, span.max_y);
            let hue = p.zone_hue(zone.outer);
            let (texts, style, x, y, claim) = if zone.depth == 0 {
                if sy1 - sy0 < 2.0 {
                    continue;
                }
                let text = format!(" {} ", zone.label);
                let width = display_width(&text);
                let width = u16::try_from(width).unwrap_or(u16::MAX);
                (
                    vec![text],
                    Style::new()
                        .fg(blend(hue, p.text, 0.15))
                        .bg(blend(p.canvas, hue, 0.22))
                        .add_modifier(Modifier::BOLD),
                    f64::midpoint(sx0, sx1) - f64::from(width) / 2.0,
                    sy0.max(f64::from(v.y)) + 0.5,
                    Claim::OverItems,
                )
            } else {
                (
                    // The whole name if it fits, else shorter.
                    INNER_LABEL_WIDTHS
                        .iter()
                        .map(|w| ellipsize(&zone.label, *w))
                        .collect(),
                    Style::new()
                        .fg(blend(hue, p.muted, 0.35))
                        .add_modifier(Modifier::ITALIC)
                        .add_modifier(p.cues.muted),
                    sx0,
                    sy0 - zoom.mul_add(0.7, 1.0),
                    Claim::Free,
                )
            };
            let (lx, ly) = (
                floor_cell(x) - i64::from(v.x),
                floor_cell(y) - i64::from(v.y),
            );
            let mut texts = texts;
            texts.dedup();
            let Some(text) = texts
                .into_iter()
                .find(|text| occupancy.claim(lx, ly, display_width(text), claim))
            else {
                continue;
            };
            put_str(
                cx,
                i64::from(v.x) + lx,
                i64::from(v.y) + ly,
                display_width(&text),
                &text,
                style,
            );
        }
    }
}
