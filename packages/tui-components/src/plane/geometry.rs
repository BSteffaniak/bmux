//! World-space geometry of a plane: item identities, rectangles and bounds.

/// A stable, caller-owned identity of an item on a plane.
///
/// Identities, not positions in a vector, name items across frames: an application keeps the
/// same `ItemId` for the same thing while items are added, removed or moved.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct ItemId(pub u64);

/// An item's rectangle in world coordinates (one unit is one cell at zoom 1): its top-left
/// corner and its size.
///
/// The right and bottom edges are computed as `x + width` and `y + height`, and the center as
/// `x + width / 2`, so callers that keep an origin and a size get exactly the values they would
/// compute themselves.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct WorldRect {
    /// Left edge.
    pub x: f64,
    /// Top edge.
    pub y: f64,
    /// Width.
    pub width: f64,
    /// Height.
    pub height: f64,
}

impl WorldRect {
    /// A rectangle at `(x, y)` of `width × height`.
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Right edge: `x + width`.
    #[must_use]
    pub fn right(&self) -> f64 {
        self.x + self.width
    }

    /// Bottom edge: `y + height`.
    #[must_use]
    pub fn bottom(&self) -> f64 {
        self.y + self.height
    }

    /// Center: `(x + width / 2, y + height / 2)`.
    #[must_use]
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// Whether every coordinate is finite and the size is not negative.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width >= 0.0
            && self.height >= 0.0
    }

    /// Whether this rectangle touches or overlaps `bounds` (edges inclusive).
    #[must_use]
    pub fn intersects(&self, bounds: &WorldBounds) -> bool {
        self.right() >= bounds.min_x
            && self.x <= bounds.max_x
            && self.bottom() >= bounds.min_y
            && self.y <= bounds.max_y
    }
}

/// An axis-aligned region of the world given by its extremes.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct WorldBounds {
    /// Left.
    pub min_x: f64,
    /// Top.
    pub min_y: f64,
    /// Right.
    pub max_x: f64,
    /// Bottom.
    pub max_y: f64,
}

impl WorldBounds {
    /// Bounds with these extremes.
    #[must_use]
    pub const fn new(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> Self {
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    /// The empty union: infinite extremes that any rectangle replaces.
    pub const EMPTY: Self = Self {
        min_x: f64::INFINITY,
        min_y: f64::INFINITY,
        max_x: f64::NEG_INFINITY,
        max_y: f64::NEG_INFINITY,
    };

    /// The smallest bounds holding every rectangle, or [`Self::EMPTY`] for none.
    #[must_use]
    pub fn union_of(rects: impl IntoIterator<Item = WorldRect>) -> Self {
        let mut bounds = Self::EMPTY;
        for rect in rects {
            bounds.include(&rect);
        }
        bounds
    }

    /// Grow these bounds to hold `rect`.
    pub fn include(&mut self, rect: &WorldRect) {
        self.min_x = self.min_x.min(rect.x);
        self.min_y = self.min_y.min(rect.y);
        self.max_x = self.max_x.max(rect.right());
        self.max_y = self.max_y.max(rect.bottom());
    }

    /// Width: `max_x - min_x`.
    #[must_use]
    pub fn width(&self) -> f64 {
        self.max_x - self.min_x
    }

    /// Height: `max_y - min_y`.
    #[must_use]
    pub fn height(&self) -> f64 {
        self.max_y - self.min_y
    }

    /// Center: the midpoints of the extremes.
    #[must_use]
    pub const fn center(&self) -> (f64, f64) {
        (
            f64::midpoint(self.min_x, self.max_x),
            f64::midpoint(self.min_y, self.max_y),
        )
    }

    /// Whether these bounds and `other` touch or overlap (edges inclusive).
    #[must_use]
    pub fn intersects(&self, other: &Self) -> bool {
        self.max_x >= other.min_x
            && self.min_x <= other.max_x
            && self.max_y >= other.min_y
            && self.min_y <= other.max_y
    }

    /// Grow these bounds to hold the point `(x, y)`.
    pub const fn include_point(&mut self, x: f64, y: f64) {
        self.min_x = self.min_x.min(x);
        self.min_y = self.min_y.min(y);
        self.max_x = self.max_x.max(x);
        self.max_y = self.max_y.max(y);
    }

    /// Whether these bounds hold all of `other` (edges inclusive).
    #[must_use]
    pub fn contains(&self, other: &Self) -> bool {
        self.min_x <= other.min_x
            && self.min_y <= other.min_y
            && self.max_x >= other.max_x
            && self.max_y >= other.max_y
    }
}

/// A compass direction for spatial navigation between items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Heading {
    /// Toward smaller x.
    Left,
    /// Toward larger x.
    Right,
    /// Toward smaller y.
    Up,
    /// Toward larger y.
    Down,
}
