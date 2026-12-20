//! Float placement within a block formatting context (CSS 2.1 §9.5).
//!
//! Coordinates are relative to the formatting context root's content box.

use bmux_css::properties::keywords::Clear;

use crate::geom::{Point, Rect, Size};

/// Which side a float sits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PlacedFloat {
    /// The margin box.
    rect: Rect,
    side: Side,
}

/// The floats placed so far in one block formatting context.
#[derive(Debug, Clone, Default)]
pub(crate) struct FloatContext {
    floats: Vec<PlacedFloat>,
    /// No float may be placed above this (rule 5: not higher than earlier floats).
    ceiling: f32,
}

const EPSILON: f32 = 0.01;

impl FloatContext {
    /// Whether no floats exist.
    pub(crate) fn is_empty(&self) -> bool {
        self.floats.is_empty()
    }

    /// The bottom of the lowest float margin box.
    pub(crate) fn bottom(&self) -> Option<f32> {
        self.floats.iter().map(|f| f.rect.bottom()).reduce(f32::max)
    }

    /// The inline extent available between floats for the band `[y, y + height)`, within
    /// `[left, right]`.
    pub(crate) fn available(&self, y: f32, height: f32, left: f32, right: f32) -> (f32, f32) {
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
    pub(crate) fn intrudes(&self, y: f32, height: f32, left: f32, right: f32) -> bool {
        let (l, r) = self.available(y, height, left, right);
        l > left + EPSILON || r < right - EPSILON
    }

    /// The smallest float bottom below `y` (the next place the band may widen).
    pub(crate) fn next_bottom_after(&self, y: f32) -> Option<f32> {
        self.floats
            .iter()
            .map(|f| f.rect.bottom())
            .filter(|&b| b > y + EPSILON)
            .reduce(f32::min)
    }

    /// Places a float margin box of `size` no higher than `min_y`, inside `[left, right]`.
    /// Returns the margin box origin.
    pub(crate) fn place(&mut self, size: Size, side: Side, min_y: f32, left: f32, right: f32) -> Point {
        let mut y = min_y.max(self.ceiling);
        // A float may not be higher than an earlier float on its own side either; the
        // ceiling covers both sides.
        loop {
            let (l, r) = self.available(y, size.height, left, right);
            let fits = r - l + EPSILON >= size.width;
            let blocked = !fits && self.intrudes(y, size.height, left, right);
            if !blocked {
                let x = match side {
                    Side::Left => l,
                    Side::Right => r - size.width,
                };
                let rect = Rect::new(x, y, size.width, size.height);
                self.floats.push(PlacedFloat { rect, side });
                self.ceiling = y;
                return rect.origin();
            }
            match self.next_bottom_after(y) {
                Some(next) => y = next,
                None => {
                    let x = match side {
                        Side::Left => left,
                        Side::Right => right - size.width,
                    };
                    let rect = Rect::new(x, y, size.width, size.height);
                    self.floats.push(PlacedFloat { rect, side });
                    self.ceiling = y;
                    return rect.origin();
                }
            }
        }
    }

    /// Raises the ceiling (floats after a line or block may not be placed above it).
    pub(crate) fn raise_ceiling(&mut self, y: f32) {
        self.ceiling = self.ceiling.max(y);
    }

    /// The position below which a box with `clear` must sit, if any float applies.
    pub(crate) fn clear_position(&self, clear: Clear, rtl: bool) -> Option<f32> {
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

    /// Finds the first position at or below `min_y` where a box of `width` (if known) and
    /// `height` fits between floats. Returns `(y, left, right)`.
    pub(crate) fn find_space(
        &self,
        min_y: f32,
        width: Option<f32>,
        height: f32,
        left: f32,
        right: f32,
    ) -> (f32, f32, f32) {
        let mut y = min_y;
        loop {
            let (l, r) = self.available(y, height, left, right);
            let fits = width.is_none_or(|w| r - l + EPSILON >= w);
            if fits || !self.intrudes(y, height, left, right) {
                return (y, l, r);
            }
            match self.next_bottom_after(y) {
                Some(next) => y = next,
                None => return (y, left, right),
            }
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

    #[test]
    fn find_space_skips_narrow_bands() {
        let mut floats = FloatContext::default();
        floats.place(Size::new(80.0, 10.0), Side::Left, 0.0, 0.0, 100.0);
        assert_eq!(floats.find_space(0.0, Some(50.0), 5.0, 0.0, 100.0), (10.0, 0.0, 100.0));
        assert_eq!(floats.find_space(0.0, Some(20.0), 5.0, 0.0, 100.0), (0.0, 80.0, 100.0));
    }
}
