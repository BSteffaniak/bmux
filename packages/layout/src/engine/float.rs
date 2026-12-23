//! Float placement within a block formatting context (CSS 2.1 §9.5).
//!
//! Coordinates are relative to the formatting context root's content box.

use std::cell::Cell;

use bmux_css::properties::keywords::Clear;

use crate::geom::{Point, Rect, Size};

/// Which side a float sits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PlacedFloat {
    /// The margin box.
    rect: Rect,
    side: Side,
}

/// A query for [`FloatContext::bfc_slot`].
#[derive(Debug, Clone, Copy)]
pub struct SlotQuery {
    pub min_y: f32,
    pub min_height: f32,
    /// The containing block's left and right edges.
    pub cb: (f32, f32),
    /// Non-auto left and right margins.
    pub margins: (f32, f32),
    pub rtl: bool,
}

/// Where a float-avoiding box may go.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BfcSlot {
    /// Whether floats affect the slot.
    pub floats: bool,
    /// The border box left edge.
    pub x: f32,
    pub y: f32,
    /// The widest border box that fits.
    pub border_width: f32,
    /// The width an auto-width box stretches to.
    pub stretch_width: f32,
    /// How tall the slot is before floats narrow it.
    pub height: f32,
}

/// The floats placed so far in one block formatting context.
///
/// The context also records the highest position any query looked at (its *probe*), so
/// flow reuse can tell whether a laid-out box depended on the floats: a box whose queries
/// all lay below every float's bottom is laid out the same wherever it moves, as long as
/// that stays true (see `block`'s flow records).
#[derive(Debug, Clone)]
pub struct FloatContext {
    floats: Vec<PlacedFloat>,
    /// No float may be placed above this (rule 5: not higher than earlier floats).
    ceiling: f32,
    /// The lowest block position a query asked about since the probe was last started.
    probe: Cell<f32>,
    /// The highest ceiling asked for since [`Self::start_raised`] (what a flow record
    /// raises the ceiling to wherever it is replayed, whatever the ceiling was before).
    raised: Cell<f32>,
}

impl Default for FloatContext {
    fn default() -> Self {
        Self {
            floats: Vec::new(),
            // Floats may sit above the context's top (in boxes pulled up by negative margins).
            ceiling: f32::NEG_INFINITY,
            probe: Cell::new(f32::INFINITY),
            raised: Cell::new(f32::NEG_INFINITY),
        }
    }
}

const EPSILON: f32 = 0.01;

impl FloatContext {
    /// Whether no float has been placed.
    pub const fn is_empty(&self) -> bool {
        self.floats.is_empty()
    }

    /// The bottom of the lowest float margin box.
    pub fn bottom(&self) -> Option<f32> {
        self.note_every();
        self.lowest()
    }

    /// Record a query that every float bears on, wherever it is, and so would any float
    /// placed before a replay of what asked (even when none is placed now).
    pub fn note_every(&self) {
        self.probe.set(f32::NEG_INFINITY);
    }

    /// The bottom of the lowest float margin box, without counting as a query.
    pub fn lowest(&self) -> Option<f32> {
        self.floats.iter().map(|f| f.rect.bottom()).reduce(f32::max)
    }

    /// How many floats were placed.
    pub const fn len(&self) -> usize {
        self.floats.len()
    }

    /// Record a query about position `y` (a query that can see floats).
    pub fn note(&self, y: f32) {
        if !self.floats.is_empty() || y.is_finite() {
            self.probe.set(self.probe.get().min(y));
        }
    }

    /// Start probing: returns the probe so far, to hand back to [`Self::end_probe`].
    pub const fn start_probe(&self) -> f32 {
        self.probe.replace(f32::INFINITY)
    }

    /// End probing: returns the lowest position queried since [`Self::start_probe`], and
    /// keeps it in the enclosing probe.
    pub fn end_probe(&self, outer: f32) -> f32 {
        let inner = self.probe.get();
        self.probe.set(outer.min(inner));
        inner
    }

    /// Whether no float reaches below `y`, so queries at or below it see none.
    pub fn clear_below(&self, y: f32) -> bool {
        self.lowest().is_none_or(|bottom| bottom <= y + EPSILON)
    }

    /// The inline extent available between floats for the band `[y, y + height)`, within
    /// `[left, right]`.
    pub fn available(&self, y: f32, height: f32, left: f32, right: f32) -> (f32, f32) {
        self.note(y);
        let mut l = left;
        let mut r = right;
        let bottom = y + height.max(EPSILON);
        for f in &self.floats {
            if f.rect.y < bottom - EPSILON && f.rect.bottom() > y + EPSILON
                || (height <= 0.0 && f.rect.y <= y + EPSILON && f.rect.bottom() > y + EPSILON)
            {
                match f.side {
                    Side::Left => l = l.max(f.rect.right()),
                    Side::Right => r = r.min(f.rect.x),
                }
            }
        }
        (l, r)
    }

    /// Whether any float narrows the band.
    pub fn intrudes(&self, y: f32, height: f32, left: f32, right: f32) -> bool {
        let (l, r) = self.available(y, height, left, right);
        l > left + EPSILON || r < right - EPSILON
    }

    /// The smallest float bottom below `y` (the next place the band may widen).
    pub fn next_bottom_after(&self, y: f32) -> Option<f32> {
        self.note(y);
        self.floats
            .iter()
            .map(|f| f.rect.bottom())
            .filter(|&b| b > y + EPSILON)
            .reduce(f32::min)
    }

    /// Places a float margin box of `size` no higher than `min_y`, inside `[left, right]`.
    /// Returns the margin box origin.
    pub fn place(&mut self, outer: Size, side: Side, min_y: f32, left: f32, right: f32) -> Point {
        let mut y = min_y.max(self.ceiling);
        // A float may not be higher than an earlier float on its own side either; the
        // ceiling covers both sides.
        loop {
            let (l, r) = self.available(y, outer.height, left, right);
            let fits = r - l + EPSILON >= outer.width;
            let blocked = !fits && self.intrudes(y, outer.height, left, right);
            if !blocked {
                let x = match side {
                    Side::Left => l,
                    Side::Right => r - outer.width,
                };
                let rect = Rect::new(x, y, outer.width, outer.height);
                self.floats.push(PlacedFloat { rect, side });
                self.ceiling = y;
                return rect.origin();
            }
            if let Some(next) = self.next_bottom_after(y) {
                y = next;
            } else {
                let x = match side {
                    Side::Left => left,
                    Side::Right => right - outer.width,
                };
                let rect = Rect::new(x, y, outer.width, outer.height);
                self.floats.push(PlacedFloat { rect, side });
                self.ceiling = y;
                return rect.origin();
            }
        }
    }

    /// Raises the ceiling (floats after a line or block may not be placed above it).
    pub fn raise_ceiling(&mut self, y: f32) {
        self.ceiling = self.ceiling.max(y);
        self.raised.set(self.raised.get().max(y));
    }

    /// Start tracking the ceilings asked for: returns those so far, to hand back to
    /// [`Self::end_raised`].
    pub const fn start_raised(&self) -> f32 {
        self.raised.replace(f32::NEG_INFINITY)
    }

    /// End tracking: the highest ceiling asked for since [`Self::start_raised`], kept in
    /// the enclosing tracking.
    pub fn end_raised(&self, outer: f32) -> f32 {
        let inner = self.raised.get();
        self.raised.set(outer.max(inner));
        inner
    }

    /// The position below which a box with `clear` must sit, if any float applies.
    pub fn clear_position(&self, clear: Clear, rtl: bool) -> Option<f32> {
        if clear != Clear::None {
            self.note(f32::NEG_INFINITY);
        }
        let (left, right) = match clear {
            Clear::None => return None,
            Clear::Left => (true, false),
            Clear::Right => (false, true),
            Clear::Both => (true, true),
            Clear::InlineStart => (!rtl, rtl),
            Clear::InlineEnd => (rtl, !rtl),
        };
        self.floats
            .iter()
            .filter(|f| match f.side {
                Side::Left => left,
                Side::Right => right,
            })
            .map(|f| f.rect.bottom())
            .reduce(f32::max)
    }

    /// The right edge of left floats and the left edge of right floats overlapping the band
    /// `[y, y + height)` (a zero height band overlaps floats containing `y`).
    fn float_edges(&self, y: f32, height: f32) -> (Option<f32>, Option<f32>) {
        self.note(y);
        let mut left: Option<f32> = None;
        let mut right: Option<f32> = None;
        let bottom = y + height.max(0.0);
        for f in &self.floats {
            let overlaps = if height > EPSILON {
                f.rect.y < bottom - EPSILON && f.rect.bottom() > y + EPSILON
            } else {
                f.rect.y <= y + EPSILON && f.rect.bottom() > y + EPSILON
            };
            // Floats with an empty margin box do not narrow anything.
            if !overlaps || f.rect.width <= EPSILON {
                continue;
            }
            match f.side {
                Side::Left => {
                    left = Some(left.map_or_else(|| f.rect.right(), |l| l.max(f.rect.right())));
                }
                Side::Right => right = Some(right.map_or(f.rect.x, |r| r.min(f.rect.x))),
            }
        }
        (left, right)
    }

    /// Whether any float extends below `y`.
    pub fn has_active(&self, y: f32) -> bool {
        self.note(y);
        self.floats.iter().any(|f| f.rect.bottom() > y + EPSILON)
    }

    /// The slot for a box that establishes a new formatting context and must avoid floats
    /// (CSS 2.1 §9.5): its border box may not overlap float margin boxes, but its margins
    /// may. `cb` is the containing block's inline extent, `margins` the non-auto
    /// (start-relative left, right) margins.
    pub fn bfc_slot(&self, q: &SlotQuery) -> BfcSlot {
        let (cb_l, cb_r) = q.cb;
        let (ml, mr) = q.margins;
        let no_floats = BfcSlot {
            floats: false,
            x: cb_l + ml,
            y: q.min_y,
            border_width: cb_r - cb_l - ml - mr,
            stretch_width: cb_r - cb_l - ml - mr,
            height: f32::INFINITY,
        };
        if !self.has_active(q.min_y) {
            return no_floats;
        }
        let y = q.min_y;
        let (left, right) = self.float_edges(y, q.min_height);
        // The slot ends where a lower float narrows it.
        let mut height = f32::INFINITY;
        for f in &self.floats {
            if f.rect.y + EPSILON < y + q.min_height.max(0.0) || f.rect.width <= EPSILON {
                continue;
            }
            let narrows = match f.side {
                Side::Left => left.is_none_or(|l| f.rect.right() > l + EPSILON),
                Side::Right => right.is_none_or(|r| f.rect.x < r - EPSILON),
            };
            if narrows {
                height = height.min(f.rect.y - y);
            }
        }
        // Work in lead (inline start) / trail terms: distances from each containing
        // block edge.
        let (lead_float, trail_float, lead_cb, trail_cb, lead_m, trail_m) = if q.rtl {
            (
                right.map(|r| cb_r - r),
                left.map(|l| l - cb_l),
                0.0,
                0.0,
                mr,
                ml,
            )
        } else {
            (
                left.map(|l| l - cb_l),
                right.map(|r| cb_r - r),
                0.0,
                0.0,
                ml,
                mr,
            )
        };
        let fit_lead = match (lead_float, trail_float) {
            (Some(f), _) => f.max(lead_cb + lead_m),
            (None, Some(_)) => (lead_cb + lead_m).max(lead_cb),
            (None, None) => lead_cb + lead_m,
        };
        let fit_trail = match (lead_float, trail_float) {
            (_, Some(f)) => f.max(trail_cb),
            (Some(_), None) => trail_cb,
            (None, None) => (trail_cb + trail_m).min(trail_cb),
        };
        let stretch_trail = match (lead_float, trail_float) {
            (_, Some(f)) => f.max(trail_cb + trail_m),
            (Some(_), None) => (trail_cb + trail_m).max(trail_cb),
            (None, None) => trail_cb + trail_m,
        };
        let total = cb_r - cb_l;
        let (fit_left, fit_right) = if q.rtl {
            (fit_trail, fit_lead)
        } else {
            (fit_lead, fit_trail)
        };
        let stretch = total - fit_lead - stretch_trail;
        BfcSlot {
            floats: true,
            x: cb_l + fit_left,
            y,
            border_width: total - fit_left - fit_right,
            stretch_width: stretch,
            height,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_stack_horizontally_then_wrap() {
        let mut floats = FloatContext::default();
        let a = floats.place(Size::new(40.0, 10.0), Side::Left, 0.0, 0.0, 100.0);
        let b = floats.place(Size::new(40.0, 20.0), Side::Left, 0.0, 0.0, 100.0);
        let c = floats.place(Size::new(40.0, 10.0), Side::Left, 0.0, 0.0, 100.0);
        assert_eq!(a, Point::new(0.0, 0.0));
        assert_eq!(b, Point::new(40.0, 0.0));
        // No room beside the second float until it ends.
        assert_eq!(c, Point::new(0.0, 20.0));
    }

    #[test]
    fn right_floats_and_available_band() {
        let mut floats = FloatContext::default();
        floats.place(Size::new(30.0, 10.0), Side::Right, 0.0, 0.0, 100.0);
        floats.place(Size::new(20.0, 30.0), Side::Left, 0.0, 0.0, 100.0);
        assert_eq!(floats.available(0.0, 5.0, 0.0, 100.0), (20.0, 70.0));
        assert_eq!(floats.available(15.0, 5.0, 0.0, 100.0), (20.0, 100.0));
        assert_eq!(floats.clear_position(Clear::Right, false), Some(10.0));
        assert_eq!(floats.clear_position(Clear::Both, false), Some(30.0));
    }
}
