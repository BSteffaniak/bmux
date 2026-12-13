//! Ground-plane vector math for the game core.
//!
//! The world is a ground plane seen from above: `x` points east and `z` points north. Angles
//! turn from `+x` toward `+z` (counter-clockwise seen from above), so heading 0 faces east,
//! heading π/2 faces north, and a quarter turn toward `+z` is a turn to the left; positive
//! angular velocity turns the same way. A right-handed renderer with `y` up places a ground
//! point at `(x, 0, −z)`: at `(x, 0, z)` it would draw the mirror image, left turns going
//! right. Every transcendental goes through `libm`, so results are the same bits on every
//! platform.

use std::ops::{Add, AddAssign, Div, Mul, Neg, Sub, SubAssign};

/// π.
pub const PI: f64 = std::f64::consts::PI;
/// 2π.
pub const TAU: f64 = std::f64::consts::TAU;

/// A point or direction on the ground plane.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Vec2 {
    /// East.
    pub x: f64,
    /// North.
    pub z: f64,
}

impl Vec2 {
    /// The origin.
    pub const ZERO: Self = Self::new(0.0, 0.0);

    /// A vector from its components.
    pub const fn new(x: f64, z: f64) -> Self {
        Self { x, z }
    }

    /// The unit vector at `angle` (from `+x` toward `+z`).
    pub fn from_angle(angle: f64) -> Self {
        Self::new(libm::cos(angle), libm::sin(angle))
    }

    /// Dot product.
    pub fn dot(self, other: Self) -> f64 {
        self.x.mul_add(other.x, self.z * other.z)
    }

    /// The 2D cross product (`self.x * other.z - self.z * other.x`).
    pub fn cross(self, other: Self) -> f64 {
        self.x.mul_add(other.z, -(self.z * other.x))
    }

    /// Squared length.
    pub fn length_squared(self) -> f64 {
        self.dot(self)
    }

    /// Length.
    pub fn length(self) -> f64 {
        libm::sqrt(self.length_squared())
    }

    /// The unit vector the same way, or zero for a (near) zero vector.
    pub fn normalized(self) -> Self {
        let length = self.length();
        if length > 1e-12 {
            self / length
        } else {
            Self::ZERO
        }
    }

    /// This vector turned a quarter turn toward `+z` from `+x` (to the left of a heading).
    pub const fn perp(self) -> Self {
        Self::new(-self.z, self.x)
    }

    /// The angle of this vector (from `+x` toward `+z`).
    pub fn angle(self) -> f64 {
        libm::atan2(self.z, self.x)
    }

    /// Distance to `other`.
    pub fn distance(self, other: Self) -> f64 {
        (other - self).length()
    }

    /// The point `t` of the way to `other`.
    pub fn lerp(self, other: Self, t: f64) -> Self {
        self + (other - self) * t
    }

    /// Whether both components are finite.
    pub const fn is_finite(self) -> bool {
        self.x.is_finite() && self.z.is_finite()
    }

    /// Component-wise minimum.
    pub const fn min(self, other: Self) -> Self {
        Self::new(self.x.min(other.x), self.z.min(other.z))
    }

    /// Component-wise maximum.
    pub const fn max(self, other: Self) -> Self {
        Self::new(self.x.max(other.x), self.z.max(other.z))
    }
}

impl Add for Vec2 {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Self::new(self.x + other.x, self.z + other.z)
    }
}

impl AddAssign for Vec2 {
    fn add_assign(&mut self, other: Self) {
        *self = *self + other;
    }
}

impl Sub for Vec2 {
    type Output = Self;
    fn sub(self, other: Self) -> Self {
        Self::new(self.x - other.x, self.z - other.z)
    }
}

impl SubAssign for Vec2 {
    fn sub_assign(&mut self, other: Self) {
        *self = *self - other;
    }
}

impl Mul<f64> for Vec2 {
    type Output = Self;
    fn mul(self, scale: f64) -> Self {
        Self::new(self.x * scale, self.z * scale)
    }
}

impl Div<f64> for Vec2 {
    type Output = Self;
    fn div(self, scale: f64) -> Self {
        Self::new(self.x / scale, self.z / scale)
    }
}

impl Neg for Vec2 {
    type Output = Self;
    fn neg(self) -> Self {
        Self::new(-self.x, -self.z)
    }
}

/// An axis-aligned rectangle on the ground.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Aabb {
    /// South-west corner.
    pub min: Vec2,
    /// North-east corner.
    pub max: Vec2,
}

impl Aabb {
    /// The rectangle between two corners.
    pub const fn new(min: Vec2, max: Vec2) -> Self {
        Self { min, max }
    }

    /// The rectangle centred on `center` extending `half` each way.
    pub fn around(center: Vec2, half: Vec2) -> Self {
        Self::new(center - half, center + half)
    }

    /// The smallest rectangle holding every point.
    pub fn of_points(points: &[Vec2]) -> Self {
        let first = points.first().copied().unwrap_or_default();
        points.iter().fold(Self::new(first, first), |aabb, point| {
            Self::new(aabb.min.min(*point), aabb.max.max(*point))
        })
    }

    /// Centre.
    pub fn center(self) -> Vec2 {
        (self.min + self.max) * 0.5
    }

    /// Half extents.
    pub fn half(self) -> Vec2 {
        (self.max - self.min) * 0.5
    }

    /// Width along `x`.
    pub fn width(self) -> f64 {
        self.max.x - self.min.x
    }

    /// Depth along `z`.
    pub fn depth(self) -> f64 {
        self.max.z - self.min.z
    }

    /// This rectangle grown by `margin` on every side (shrunk for a negative margin).
    pub fn inflate(self, margin: f64) -> Self {
        let grow = Vec2::new(margin, margin);
        Self::new(self.min - grow, self.max + grow)
    }

    /// Whether the rectangles overlap (touching does not count).
    pub fn overlaps(self, other: Self) -> bool {
        self.min.x < other.max.x
            && other.min.x < self.max.x
            && self.min.z < other.max.z
            && other.min.z < self.max.z
    }

    /// Whether `point` lies inside (or on the edge).
    pub fn contains(self, point: Vec2) -> bool {
        point.x >= self.min.x
            && point.x <= self.max.x
            && point.z >= self.min.z
            && point.z <= self.max.z
    }
}

/// `angle` wrapped into `[-π, π]`.
pub fn wrap_angle(angle: f64) -> f64 {
    libm::remainder(angle, TAU)
}

/// `current` moved toward `target` by at most `step`.
pub fn approach(current: f64, target: f64, step: f64) -> f64 {
    if current < target {
        (current + step).min(target)
    } else {
        (current - step).max(target)
    }
}

/// The cell holding `value` among `count` cells of `size` from `origin`, clamped to the range.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped to [0, count - 1] first
pub fn cell_of(value: f64, origin: f64, size: f64, count: u32) -> u32 {
    let cell = libm::floor((value - origin) / size);
    if cell.is_nan() || cell <= 0.0 {
        0
    } else {
        cell.min(f64::from(count.saturating_sub(1))) as u32
    }
}

/// `value` as an index, saturating (for counts derived from geometry).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped to [0, max] first
pub fn floor_to_u32(value: f64, max: u32) -> u32 {
    let value = libm::floor(value);
    if value.is_nan() || value <= 0.0 {
        0
    } else {
        value.min(f64::from(max)) as u32
    }
}

/// A slice length or index as `u32` (every collection in the game is far smaller).
pub fn index_u32(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// A `u32` index as `usize`.
pub fn index_usize(index: u32) -> usize {
    usize::try_from(index).unwrap_or(usize::MAX)
}

/// Whether segment `a0 -> a1` crosses segment `b0 -> b1`.
pub fn segments_cross(a0: Vec2, a1: Vec2, b0: Vec2, b1: Vec2) -> bool {
    let da = a1 - a0;
    let db = b1 - b0;
    let denominator = da.cross(db);
    if denominator.abs() < 1e-12 {
        return false;
    }
    let offset = b0 - a0;
    let t = offset.cross(db) / denominator;
    let u = offset.cross(da) / denominator;
    (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u)
}
