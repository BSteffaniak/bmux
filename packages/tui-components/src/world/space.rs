//! Three-dimensional vectors: the world's points and directions.

/// A point or direction in world coordinates (right-handed, `y` up).
///
/// Arithmetic is IEEE basic operations and fused multiply-adds only, so it is bit-identical on
/// every system.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Vec3 {
    /// Right.
    pub x: f64,
    /// Up.
    pub y: f64,
    /// Toward the viewer of the default camera.
    pub z: f64,
}

impl Vec3 {
    /// The origin.
    pub const ZERO: Self = Self::new(0.0, 0.0, 0.0);
    /// The unit `x` axis.
    pub const X: Self = Self::new(1.0, 0.0, 0.0);
    /// The unit `y` axis (up).
    pub const Y: Self = Self::new(0.0, 1.0, 0.0);
    /// The unit `z` axis.
    pub const Z: Self = Self::new(0.0, 0.0, 1.0);

    /// The vector `(x, y, z)`.
    #[must_use]
    pub const fn new(x: f64, y: f64, z: f64) -> Self {
        Self { x, y, z }
    }

    /// `self · factor`.
    #[must_use]
    pub const fn scale(self, factor: f64) -> Self {
        Self::new(self.x * factor, self.y * factor, self.z * factor)
    }

    /// `self + other · factor`, one rounding per component.
    #[must_use]
    pub const fn add_scaled(self, other: Self, factor: f64) -> Self {
        Self::new(
            other.x.mul_add(factor, self.x),
            other.y.mul_add(factor, self.y),
            other.z.mul_add(factor, self.z),
        )
    }

    /// The dot product.
    #[must_use]
    pub const fn dot(self, other: Self) -> f64 {
        self.x
            .mul_add(other.x, self.y.mul_add(other.y, self.z * other.z))
    }

    /// The cross product `self × other`.
    #[must_use]
    pub const fn cross(self, other: Self) -> Self {
        Self::new(
            self.y.mul_add(other.z, -(self.z * other.y)),
            self.z.mul_add(other.x, -(self.x * other.z)),
            self.x.mul_add(other.y, -(self.y * other.x)),
        )
    }

    /// The length.
    #[must_use]
    pub fn length(self) -> f64 {
        self.dot(self).sqrt()
    }

    /// The unit vector in this direction, or `None` for a vector shorter than `1e-12` or not
    /// finite.
    #[must_use]
    pub fn normalized(self) -> Option<Self> {
        let length = self.length();
        (length.is_finite() && length >= 1.0e-12).then(|| self.scale(1.0 / length))
    }

    /// Whether every component is finite.
    #[must_use]
    pub const fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.z.is_finite()
    }

    /// The point a fraction `t` of the way from `self` to `other`.
    #[must_use]
    pub const fn lerp(self, other: Self, t: f64) -> Self {
        self.add_scaled(
            Self::new(other.x - self.x, other.y - self.y, other.z - self.z),
            t,
        )
    }
}

/// The unit vector of a yaw and a pitch, in radians.
///
/// The yaw turns about `y`, from `+z` toward `+x`; the pitch rises from the horizontal plane.
/// It is the direction a camera at that orbit angle sits from its target, and the normal of a
/// surface turned by them.
#[must_use]
pub fn direction(yaw: f64, pitch: f64) -> Vec3 {
    let (sin_yaw, cos_yaw) = (libm::sin(yaw), libm::cos(yaw));
    let (sin_pitch, cos_pitch) = (libm::sin(pitch), libm::cos(pitch));
    Vec3::new(cos_pitch * sin_yaw, sin_pitch, cos_pitch * cos_yaw)
}

impl std::ops::Add for Vec3 {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self::new(self.x + other.x, self.y + other.y, self.z + other.z)
    }
}

impl std::ops::Sub for Vec3 {
    type Output = Self;

    fn sub(self, other: Self) -> Self {
        Self::new(self.x - other.x, self.y - other.y, self.z - other.z)
    }
}

impl std::ops::Neg for Vec3 {
    type Output = Self;

    fn neg(self) -> Self {
        Self::new(-self.x, -self.y, -self.z)
    }
}
