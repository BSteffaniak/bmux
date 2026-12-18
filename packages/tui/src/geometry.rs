//! Terminal-space geometry types.

/// A terminal-space point measured in cells.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Point {
    /// Zero-based column.
    pub x: u16,
    /// Zero-based row.
    pub y: u16,
}

impl Point {
    /// Create a point.
    #[must_use]
    pub const fn new(x: u16, y: u16) -> Self {
        Self { x, y }
    }
}

/// A terminal-space size measured in cells.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Size {
    /// Width in terminal columns.
    pub width: u16,
    /// Height in terminal rows.
    pub height: u16,
}

impl Size {
    /// Create a size.
    #[must_use]
    pub const fn new(width: u16, height: u16) -> Self {
        Self { width, height }
    }

    /// Return true when either dimension is zero.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// Insets from a rectangle edge, measured in terminal cells.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Insets {
    /// Top inset.
    pub top: u16,
    /// Right inset.
    pub right: u16,
    /// Bottom inset.
    pub bottom: u16,
    /// Left inset.
    pub left: u16,
}

impl Insets {
    /// Create edge insets.
    #[must_use]
    pub const fn new(top: u16, right: u16, bottom: u16, left: u16) -> Self {
        Self {
            top,
            right,
            bottom,
            left,
        }
    }

    /// Create the same inset for every edge.
    #[must_use]
    pub const fn all(value: u16) -> Self {
        Self {
            top: value,
            right: value,
            bottom: value,
            left: value,
        }
    }

    /// Combined horizontal inset.
    #[must_use]
    pub const fn horizontal(self) -> u16 {
        self.left.saturating_add(self.right)
    }

    /// Combined vertical inset.
    #[must_use]
    pub const fn vertical(self) -> u16 {
        self.top.saturating_add(self.bottom)
    }
}

/// A terminal-space rectangle measured in cells.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Rect {
    /// Left column.
    pub x: u16,
    /// Top row.
    pub y: u16,
    /// Width in terminal columns.
    pub width: u16,
    /// Height in terminal rows.
    pub height: u16,
}

impl Rect {
    /// Create a rectangle.
    #[must_use]
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Return the rectangle size.
    #[must_use]
    pub const fn size(self) -> Size {
        Size::new(self.width, self.height)
    }

    /// Return true when either dimension is zero.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Exclusive right edge.
    #[must_use]
    pub const fn right(self) -> u16 {
        self.x.saturating_add(self.width)
    }

    /// Exclusive bottom edge.
    #[must_use]
    pub const fn bottom(self) -> u16 {
        self.y.saturating_add(self.height)
    }

    /// Return true when the point is inside this rectangle.
    #[must_use]
    pub const fn contains(self, point: Point) -> bool {
        point.x >= self.x && point.x < self.right() && point.y >= self.y && point.y < self.bottom()
    }

    /// Return this rectangle inset by the supplied edge distances.
    #[must_use]
    pub const fn inset(self, insets: Insets) -> Self {
        let x = self.x.saturating_add(insets.left);
        let y = self.y.saturating_add(insets.top);
        let width = self.width.saturating_sub(insets.horizontal());
        let height = self.height.saturating_sub(insets.vertical());
        Self::new(x, y, width, height)
    }

    /// Return the intersection of two rectangles.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        let x = max_u16(self.x, other.x);
        let y = max_u16(self.y, other.y);
        let right = min_u16(self.right(), other.right());
        let bottom = min_u16(self.bottom(), other.bottom());
        Self::new(x, y, right.saturating_sub(x), bottom.saturating_sub(y))
    }

    /// Place a `size` popup next to this anchor (a control, or a text
    /// cursor cell) within `bounds`: below the anchor, or above it when
    /// there is no room below; its left edge on the anchor's
    /// ([`PopupAlign::Start`]) or its right edge on the anchor's
    /// ([`PopupAlign::End`]); shifted and shrunk to stay inside `bounds`.
    #[must_use]
    pub const fn popup(self, size: Size, bounds: Self, align: PopupAlign) -> Self {
        let width = min_u16(size.width, bounds.width);
        let height = min_u16(size.height, bounds.height);
        let x = match align {
            PopupAlign::Start => self.x,
            PopupAlign::End => min_u16(self.right(), bounds.right()).saturating_sub(width),
        };
        let x = max_u16(min_u16(x, bounds.right().saturating_sub(width)), bounds.x);
        let below = self.bottom();
        let y = if below.saturating_add(height) <= bounds.bottom() {
            below
        } else if self.y >= bounds.y.saturating_add(height) {
            self.y - height
        } else {
            // No room either side: the side with more space, clamped.
            let room_below = bounds.bottom().saturating_sub(below);
            let room_above = self.y.saturating_sub(bounds.y);
            if room_below >= room_above {
                below
            } else {
                bounds.y
            }
        };
        let height = min_u16(height, bounds.bottom().saturating_sub(y));
        Self::new(x, y, width, height)
    }
}

/// Horizontal alignment of a popup to its anchor ([`Rect::popup`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PopupAlign {
    /// Popup's left edge on the anchor's left edge.
    Start,
    /// Popup's right edge on the anchor's right edge.
    End,
}

const fn min_u16(a: u16, b: u16) -> u16 {
    if a < b { a } else { b }
}

const fn max_u16(a: u16, b: u16) -> u16 {
    if a > b { a } else { b }
}

#[cfg(test)]
mod tests {
    use super::{Insets, Point, PopupAlign, Rect, Size};

    #[test]
    fn popups_open_below_or_above_and_stay_in_bounds() {
        let bounds = Rect::new(0, 0, 40, 12);
        let anchor = Rect::new(30, 2, 6, 1);
        assert_eq!(
            anchor.popup(Size::new(10, 4), bounds, PopupAlign::End),
            Rect::new(26, 3, 10, 4)
        );
        assert_eq!(
            anchor.popup(Size::new(20, 4), bounds, PopupAlign::Start),
            Rect::new(20, 3, 20, 4),
            "shifted left to fit"
        );
        let low = Rect::new(5, 10, 1, 1);
        assert_eq!(
            low.popup(Size::new(8, 4), bounds, PopupAlign::Start),
            Rect::new(5, 6, 8, 4),
            "above when there is no room below"
        );
        let tall = Rect::new(5, 6, 1, 1);
        let placed = tall.popup(Size::new(8, 20), bounds, PopupAlign::Start);
        assert!(placed.bottom() <= bounds.bottom() && placed.y >= bounds.y);
    }

    #[test]
    fn rect_contains_uses_exclusive_edges() {
        let rect = Rect::new(2, 3, 4, 5);

        assert!(rect.contains(Point::new(2, 3)));
        assert!(rect.contains(Point::new(5, 7)));
        assert!(!rect.contains(Point::new(6, 7)));
        assert!(!rect.contains(Point::new(5, 8)));
    }

    #[test]
    fn rect_inset_saturates_to_empty_size() {
        let rect = Rect::new(1, 2, 3, 4).inset(Insets::all(4));

        assert_eq!(rect, Rect::new(5, 6, 0, 0));
    }

    #[test]
    fn rect_intersection_returns_overlap() {
        let left = Rect::new(1, 1, 4, 4);
        let right = Rect::new(3, 0, 4, 3);

        assert_eq!(left.intersection(right), Rect::new(3, 1, 2, 2));
    }

    #[test]
    fn size_empty_when_any_dimension_is_zero() {
        assert!(Size::new(0, 2).is_empty());
        assert!(Size::new(2, 0).is_empty());
        assert!(!Size::new(2, 2).is_empty());
    }
}
