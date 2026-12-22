//! The 2D affine transformation matrix (the `DOMMatrix` 2D subset canvases use).

use bmux_raster::path::Transform;

/// An affine matrix `[a b c d e f]`: `x' = a x + c y + e`, `y' = b x + d y + f`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Matrix {
    /// Horizontal scale.
    pub a: f64,
    /// Vertical skew.
    pub b: f64,
    /// Horizontal skew.
    pub c: f64,
    /// Vertical scale.
    pub d: f64,
    /// Horizontal translation.
    pub e: f64,
    /// Vertical translation.
    pub f: f64,
}

impl Default for Matrix {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Matrix {
    /// The identity.
    pub const IDENTITY: Self = Self::new(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);

    /// A matrix from its six entries.
    #[must_use]
    #[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
    pub const fn new(a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) -> Self {
        Self { a, b, c, d, e, f }
    }

    /// A translation.
    #[must_use]
    pub const fn translation(x: f64, y: f64) -> Self {
        Self::new(1.0, 0.0, 0.0, 1.0, x, y)
    }

    /// A scale.
    #[must_use]
    pub const fn scaling(x: f64, y: f64) -> Self {
        Self::new(x, 0.0, 0.0, y, 0.0, 0.0)
    }

    /// A clockwise rotation (y down) by `angle` radians.
    #[must_use]
    pub fn rotation(angle: f64) -> Self {
        let (sin, cos) = (libm::sin(angle), libm::cos(angle));
        Self::new(cos, sin, -sin, cos, 0.0, 0.0)
    }

    /// The entries as `[a, b, c, d, e, f]`.
    #[must_use]
    pub const fn to_array(self) -> [f64; 6] {
        [self.a, self.b, self.c, self.d, self.e, self.f]
    }

    /// `self × other`: `other` is applied first, then `self` (how `transform()` post-multiplies
    /// the current matrix).
    #[must_use]
    pub fn multiply(&self, other: &Self) -> Self {
        Self::new(
            self.a.mul_add(other.a, self.c * other.b),
            self.b.mul_add(other.a, self.d * other.b),
            self.a.mul_add(other.c, self.c * other.d),
            self.b.mul_add(other.c, self.d * other.d),
            self.a.mul_add(other.e, self.c.mul_add(other.f, self.e)),
            self.b.mul_add(other.e, self.d.mul_add(other.f, self.f)),
        )
    }

    /// Map a point.
    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    #[must_use]
    pub const fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a.mul_add(x, self.c.mul_add(y, self.e)),
            self.b.mul_add(x, self.d.mul_add(y, self.f)),
        )
    }

    /// Map a vector (no translation).
    #[must_use]
    pub fn apply_vector(&self, x: f64, y: f64) -> (f64, f64) {
        (self.a.mul_add(x, self.c * y), self.b.mul_add(x, self.d * y))
    }

    /// The determinant.
    #[must_use]
    pub fn determinant(&self) -> f64 {
        self.a.mul_add(self.d, -(self.b * self.c))
    }

    /// Whether every entry is finite.
    #[must_use]
    pub const fn is_finite(&self) -> bool {
        self.a.is_finite()
            && self.b.is_finite()
            && self.c.is_finite()
            && self.d.is_finite()
            && self.e.is_finite()
            && self.f.is_finite()
    }

    /// Whether the matrix is the identity.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        *self == Self::IDENTITY
    }

    /// The inverse, if the matrix is invertible.
    #[must_use]
    pub fn invert(&self) -> Option<Self> {
        let det = self.determinant();
        if det == 0.0 || !det.is_finite() {
            return None;
        }
        let inv = 1.0 / det;
        Some(Self::new(
            self.d * inv,
            -self.b * inv,
            -self.c * inv,
            self.a * inv,
            self.c.mul_add(self.f, -(self.d * self.e)) * inv,
            self.b.mul_add(self.e, -(self.a * self.f)) * inv,
        ))
    }

    /// The geometric mean of the axis scales (how much lengths grow on average).
    #[must_use]
    pub fn mean_scale(&self) -> f64 {
        self.determinant().abs().sqrt()
    }

    /// The largest factor by which the matrix stretches a unit vector.
    #[must_use]
    #[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
    pub fn max_scale(&self) -> f64 {
        let (a, b, c, d) = (self.a, self.b, self.c, self.d);
        let s = a.mul_add(a, b.mul_add(b, c.mul_add(c, d * d))) / 2.0;
        let det = self.determinant();
        (s + s.mul_add(s, -(det * det)).max(0.0).sqrt()).sqrt()
    }

    /// The rasterizer's single-precision transform.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)] // Geometry is rasterized in f32.
    pub const fn to_transform(&self) -> Transform {
        Transform {
            m: [
                self.a as f32,
                self.b as f32,
                self.c as f32,
                self.d as f32,
                self.e as f32,
                self.f as f32,
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiplies_inverts_and_maps() {
        let m = Matrix::translation(10.0, 5.0).multiply(&Matrix::scaling(2.0, 3.0));
        assert_eq!(m.apply(1.0, 1.0), (12.0, 8.0));
        let inv = m.invert().unwrap();
        let (x, y) = inv.apply(12.0, 8.0);
        assert!((x - 1.0).abs() < 1e-12 && (y - 1.0).abs() < 1e-12);
        assert!(Matrix::scaling(0.0, 1.0).invert().is_none());
        let r = Matrix::rotation(core::f64::consts::FRAC_PI_2);
        let (x, y) = r.apply(1.0, 0.0);
        assert!(x.abs() < 1e-12 && (y - 1.0).abs() < 1e-12);
        assert!((Matrix::scaling(2.0, 0.5).max_scale() - 2.0).abs() < 1e-12);
    }
}
