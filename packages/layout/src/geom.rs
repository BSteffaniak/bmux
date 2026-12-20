//! Geometry primitives in CSS px (f32).

use std::ops::{Add, Sub};

/// A point.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    /// Horizontal coordinate.
    pub x: f32,
    /// Vertical coordinate.
    pub y: f32,
}

impl Point {
    /// The origin.
    pub const ZERO: Self = Self { x: 0.0, y: 0.0 };

    /// A point.
    #[must_use]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

impl Add for Point {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self::new(self.x + rhs.x, self.y + rhs.y)
    }
}

impl Sub for Point {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        Self::new(self.x - rhs.x, self.y - rhs.y)
    }
}

/// A two-dimensional size (or any per-axis pair).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord, Hash)]
pub struct Size<T = f32> {
    /// Horizontal extent.
    pub width: T,
    /// Vertical extent.
    pub height: T,
}

impl<T> Size<T> {
    /// A size.
    #[must_use]
    pub const fn new(width: T, height: T) -> Self {
        Self { width, height }
    }

    /// Applies `f` to both axes.
    #[must_use]
    pub fn map<U>(self, mut f: impl FnMut(T) -> U) -> Size<U> {
        Size {
            width: f(self.width),
            height: f(self.height),
        }
    }

    /// Combines two sizes axis by axis.
    #[must_use]
    pub fn zip_map<U, V>(self, other: Size<U>, mut f: impl FnMut(T, U) -> V) -> Size<V> {
        Size {
            width: f(self.width, other.width),
            height: f(self.height, other.height),
        }
    }
}

impl<T> Size<T> {
    /// A reference to the value along an axis.
    #[must_use]
    pub const fn get_ref(&self, axis: Axis) -> &T {
        match axis {
            Axis::Horizontal => &self.width,
            Axis::Vertical => &self.height,
        }
    }
}

impl<T: Copy> Size<T> {
    /// The value along an axis.
    #[must_use]
    pub const fn get(&self, axis: Axis) -> T {
        match axis {
            Axis::Horizontal => self.width,
            Axis::Vertical => self.height,
        }
    }

    /// Sets the value along an axis.
    pub const fn set(&mut self, axis: Axis, value: T) {
        match axis {
            Axis::Horizontal => self.width = value,
            Axis::Vertical => self.height = value,
        }
    }

    /// A size from main / cross values for an axis.
    #[must_use]
    pub const fn from_main_cross(main_axis: Axis, main: T, cross: T) -> Self {
        match main_axis {
            Axis::Horizontal => Self::new(main, cross),
            Axis::Vertical => Self::new(cross, main),
        }
    }
}

impl Size<f32> {
    /// Zero.
    pub const ZERO: Self = Self::new(0.0, 0.0);
}

impl Size<Option<f32>> {
    /// No known sizes.
    pub const NONE: Self = Self::new(None, None);

    /// Fills unknown axes from `other`.
    #[must_use]
    pub fn or(self, other: Self) -> Self {
        Self::new(self.width.or(other.width), self.height.or(other.height))
    }

    /// Unwraps both axes with a default.
    #[must_use]
    pub fn unwrap_or(self, default: Size<f32>) -> Size<f32> {
        Size::new(
            self.width.unwrap_or(default.width),
            self.height.unwrap_or(default.height),
        )
    }
}

/// A physical axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Axis {
    /// The x axis.
    Horizontal,
    /// The y axis.
    Vertical,
}

impl Axis {
    /// The other axis.
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }
}

/// A rectangle given by origin and size.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub width: f32,
    /// Height.
    pub height: f32,
}

impl Rect {
    /// The empty rectangle at the origin.
    pub const ZERO: Self = Self::new(0.0, 0.0, 0.0, 0.0);

    /// A rectangle.
    #[must_use]
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// A rectangle from an origin and size.
    #[must_use]
    pub const fn from_origin_size(origin: Point, size: Size) -> Self {
        Self::new(origin.x, origin.y, size.width, size.height)
    }

    /// The right edge.
    #[must_use]
    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    /// The bottom edge.
    #[must_use]
    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    /// The origin.
    #[must_use]
    pub const fn origin(&self) -> Point {
        Point::new(self.x, self.y)
    }

    /// The size.
    #[must_use]
    pub const fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }

    /// Translates by an offset.
    #[must_use]
    pub fn translate(&self, offset: Point) -> Self {
        Self::new(
            self.x + offset.x,
            self.y + offset.y,
            self.width,
            self.height,
        )
    }

    /// The smallest rectangle containing both.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Self::new(x, y, right - x, bottom - y)
    }

    /// The intersection (empty rectangles have zero size).
    #[must_use]
    pub fn intersect(&self, other: &Self) -> Self {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        Self::new(x, y, (right - x).max(0.0), (bottom - y).max(0.0))
    }

    /// Whether the point lies inside (left / top inclusive, right / bottom exclusive).
    #[must_use]
    pub fn contains(&self, point: Point) -> bool {
        point.x >= self.x && point.y >= self.y && point.x < self.right() && point.y < self.bottom()
    }

    /// Whether the rectangle has no area.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    /// Shrinks by edge widths.
    #[must_use]
    pub fn deflate(&self, sides: &Sides) -> Self {
        Self::new(
            self.x + sides.left,
            self.y + sides.top,
            (self.width - sides.horizontal()).max(0.0),
            (self.height - sides.vertical()).max(0.0),
        )
    }

    /// Grows by edge widths.
    #[must_use]
    pub fn inflate(&self, sides: &Sides) -> Self {
        Self::new(
            self.x - sides.left,
            self.y - sides.top,
            self.width + sides.horizontal(),
            self.height + sides.vertical(),
        )
    }
}

/// Per-side values (margins, borders, padding, insets).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord, Hash)]
pub struct Sides<T = f32> {
    /// Top.
    pub top: T,
    /// Right.
    pub right: T,
    /// Bottom.
    pub bottom: T,
    /// Left.
    pub left: T,
}

impl<T> Sides<T> {
    /// Sides from values.
    #[must_use]
    pub const fn new(top: T, right: T, bottom: T, left: T) -> Self {
        Self {
            top,
            right,
            bottom,
            left,
        }
    }

    /// Applies `f` to every side.
    #[must_use]
    pub fn map<U>(self, mut f: impl FnMut(T) -> U) -> Sides<U> {
        Sides {
            top: f(self.top),
            right: f(self.right),
            bottom: f(self.bottom),
            left: f(self.left),
        }
    }
}

impl<T: Copy> Sides<T> {
    /// The same value on every side.
    #[must_use]
    pub const fn all(value: T) -> Self {
        Self::new(value, value, value, value)
    }

    /// The start side along an axis (left or top).
    #[must_use]
    pub const fn start(&self, axis: Axis) -> T {
        match axis {
            Axis::Horizontal => self.left,
            Axis::Vertical => self.top,
        }
    }

    /// The end side along an axis (right or bottom).
    #[must_use]
    pub const fn end(&self, axis: Axis) -> T {
        match axis {
            Axis::Horizontal => self.right,
            Axis::Vertical => self.bottom,
        }
    }

    /// Sets the start side along an axis.
    pub const fn set_start(&mut self, axis: Axis, value: T) {
        match axis {
            Axis::Horizontal => self.left = value,
            Axis::Vertical => self.top = value,
        }
    }

    /// Sets the end side along an axis.
    pub const fn set_end(&mut self, axis: Axis, value: T) {
        match axis {
            Axis::Horizontal => self.right = value,
            Axis::Vertical => self.bottom = value,
        }
    }
}

impl Sides<f32> {
    /// Zero on every side.
    pub const ZERO: Self = Self::new(0.0, 0.0, 0.0, 0.0);

    /// Left plus right.
    #[must_use]
    pub fn horizontal(&self) -> f32 {
        self.left + self.right
    }

    /// Top plus bottom.
    #[must_use]
    pub fn vertical(&self) -> f32 {
        self.top + self.bottom
    }

    /// The sum along an axis.
    #[must_use]
    pub fn sum(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.horizontal(),
            Axis::Vertical => self.vertical(),
        }
    }

    /// Both sums as a size.
    #[must_use]
    pub fn sums(&self) -> Size {
        Size::new(self.horizontal(), self.vertical())
    }
}

impl Add for Sides<f32> {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self::new(
            self.top + rhs.top,
            self.right + rhs.right,
            self.bottom + rhs.bottom,
            self.left + rhs.left,
        )
    }
}

/// The space available to a box along one axis.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum AvailableSpace {
    /// A definite amount.
    Definite(f32),
    /// Lay out under a min-content constraint.
    MinContent,
    /// Lay out under a max-content constraint.
    #[default]
    MaxContent,
}

impl AvailableSpace {
    /// The definite amount, if any.
    #[must_use]
    pub const fn definite(self) -> Option<f32> {
        match self {
            Self::Definite(value) => Some(value),
            _ => None,
        }
    }

    /// Whether this is a definite amount.
    #[must_use]
    pub const fn is_definite(self) -> bool {
        matches!(self, Self::Definite(_))
    }

    /// Subtracts from a definite amount.
    #[must_use]
    pub fn shrink(self, amount: f32) -> Self {
        match self {
            Self::Definite(value) => Self::Definite((value - amount).max(0.0)),
            other => other,
        }
    }

    /// The definite amount or a fallback for intrinsic constraints.
    #[must_use]
    pub fn unwrap_or(self, fallback: f32) -> f32 {
        self.definite().unwrap_or(fallback)
    }

    /// Converts to a size: definite values as is, min-content as 0, max-content as infinity.
    #[must_use]
    pub const fn to_f32(self) -> f32 {
        match self {
            Self::Definite(value) => value,
            Self::MinContent => 0.0,
            Self::MaxContent => f32::INFINITY,
        }
    }
}

impl From<Option<f32>> for AvailableSpace {
    fn from(value: Option<f32>) -> Self {
        value.map_or(Self::MaxContent, Self::Definite)
    }
}

/// Clamps `value` between optional bounds; the minimum wins over the maximum (CSS 2.1 §10.4).
#[must_use]
pub const fn clamp_opt(value: f32, min: Option<f32>, max: Option<f32>) -> f32 {
    let mut value = value;
    if let Some(max) = max {
        value = value.min(max);
    }
    if let Some(min) = min {
        value = value.max(min);
    }
    value
}

/// Clamps an optional size.
#[must_use]
pub fn clamp_size(
    value: Size<Option<f32>>,
    min: Size<Option<f32>>,
    max: Size<Option<f32>>,
) -> Size<Option<f32>> {
    Size::new(
        value.width.map(|w| clamp_opt(w, min.width, max.width)),
        value.height.map(|h| clamp_opt(h, min.height, max.height)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_union_and_intersect() {
        let a = Rect::new(0.0, 0.0, 10.0, 10.0);
        let b = Rect::new(5.0, 5.0, 10.0, 10.0);
        assert_eq!(a.union(&b), Rect::new(0.0, 0.0, 15.0, 15.0));
        assert_eq!(a.intersect(&b), Rect::new(5.0, 5.0, 5.0, 5.0));
        assert!(a.contains(Point::new(0.0, 9.9)));
        assert!(!a.contains(Point::new(10.0, 5.0)));
    }

    #[test]
    fn clamp_min_wins() {
        assert!((clamp_opt(50.0, Some(80.0), Some(60.0)) - 80.0).abs() < f32::EPSILON);
        assert!((clamp_opt(50.0, None, Some(40.0)) - 40.0).abs() < f32::EPSILON);
    }

    #[test]
    fn available_space_shrinks() {
        assert_eq!(
            AvailableSpace::Definite(10.0).shrink(4.0),
            AvailableSpace::Definite(6.0)
        );
        assert_eq!(
            AvailableSpace::MinContent.shrink(4.0),
            AvailableSpace::MinContent
        );
    }
}
