//! Instance transforms: where a mesh stands, how it is turned and how large it is.

use crate::world::Vec3;

/// A placement of a mesh: scale, then roll, pitch and yaw, then translation.
///
/// The angles follow [`crate::world::direction`]: the yaw turns about `y` from `+z` toward
/// `+x`, the pitch raises `+z` toward `+y`, and the roll turns about `z` from `+x` toward `+y`.
/// A transform with yaw and pitch carries `+z` to `direction(yaw, pitch)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform {
    /// Where the mesh's origin goes.
    pub translation: Vec3,
    /// The turn about `y`, in radians.
    pub yaw: f64,
    /// The rise of `+z` toward `+y`, in radians.
    pub pitch: f64,
    /// The turn about `z`, in radians.
    pub roll: f64,
    /// The scale along each local axis.
    pub scale: Vec3,
}

impl Transform {
    /// No change.
    pub const IDENTITY: Self = Self {
        translation: Vec3::ZERO,
        yaw: 0.0,
        pitch: 0.0,
        roll: 0.0,
        scale: Vec3::new(1.0, 1.0, 1.0),
    };

    /// A translation to `translation`.
    #[must_use]
    pub const fn at(translation: Vec3) -> Self {
        Self {
            translation,
            ..Self::IDENTITY
        }
    }

    /// Return this transform turned by `yaw` about `y`.
    #[must_use]
    pub const fn yawed(mut self, yaw: f64) -> Self {
        self.yaw = yaw;
        self
    }

    /// Return this transform with a yaw, a pitch and a roll.
    #[must_use]
    pub const fn rotated(mut self, yaw: f64, pitch: f64, roll: f64) -> Self {
        self.yaw = yaw;
        self.pitch = pitch;
        self.roll = roll;
        self
    }

    /// Return this transform with a scale per axis.
    #[must_use]
    pub const fn scaled(mut self, scale: Vec3) -> Self {
        self.scale = scale;
        self
    }

    /// The matrix and translation of this transform (`libm` sine and cosine).
    #[must_use]
    pub fn affine(&self) -> Affine {
        let (sy, cy) = (libm::sin(self.yaw), libm::cos(self.yaw));
        let (sp, cp) = (libm::sin(self.pitch), libm::cos(self.pitch));
        let (sr, cr) = (libm::sin(self.roll), libm::cos(self.roll));
        // R = Ry(yaw) · Rx(−pitch) · Rz(roll), so +z goes to direction(yaw, pitch).
        let yaw = [[cy, 0.0, sy], [0.0, 1.0, 0.0], [-sy, 0.0, cy]];
        let pitch = [[1.0, 0.0, 0.0], [0.0, cp, sp], [0.0, -sp, cp]];
        let roll = [[cr, -sr, 0.0], [sr, cr, 0.0], [0.0, 0.0, 1.0]];
        let rotation = multiply(&multiply(&yaw, &pitch), &roll);
        let scale = [self.scale.x, self.scale.y, self.scale.z];
        let mut matrix = [[0.0; 3]; 3];
        for (row, rotation_row) in matrix.iter_mut().zip(rotation) {
            for ((entry, rotation), scale) in row.iter_mut().zip(rotation_row).zip(scale) {
                *entry = rotation * scale;
            }
        }
        Affine {
            matrix,
            translation: self.translation,
        }
    }
}

impl Default for Transform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// A linear map and a translation: `p ↦ matrix · p + translation`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Affine {
    /// The linear part, by rows.
    pub matrix: [[f64; 3]; 3],
    /// The translation.
    pub translation: Vec3,
}

impl Affine {
    /// The identity.
    pub const IDENTITY: Self = Self {
        matrix: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        translation: Vec3::ZERO,
    };

    /// A translation only.
    #[must_use]
    pub const fn translation(translation: Vec3) -> Self {
        Self {
            translation,
            ..Self::IDENTITY
        }
    }

    /// `matrix · point + translation`.
    #[must_use]
    #[allow(clippy::inline_always)] // Compiled for the kernels that call it: see `dispatch!`.
    #[inline(always)]
    pub const fn apply(&self, point: Vec3) -> Vec3 {
        let linear = self.apply_vector(point);
        Vec3::new(
            linear.x + self.translation.x,
            linear.y + self.translation.y,
            linear.z + self.translation.z,
        )
    }

    /// `matrix · vector`.
    #[must_use]
    #[allow(clippy::inline_always)] // Compiled for the kernels that call it: see `dispatch!`.
    #[inline(always)]
    pub const fn apply_vector(&self, vector: Vec3) -> Vec3 {
        let m = &self.matrix;
        Vec3::new(row(m[0], vector), row(m[1], vector), row(m[2], vector))
    }

    /// `self` after `inner`: the map `p ↦ self(inner(p))`.
    #[must_use]
    pub fn then_after(&self, inner: &Self) -> Self {
        Self {
            matrix: multiply(&self.matrix, &inner.matrix),
            translation: self.apply(inner.translation),
        }
    }

    /// The determinant of the linear part (negative for a mirroring map).
    #[must_use]
    pub const fn determinant(&self) -> f64 {
        let m = &self.matrix;
        let minor0 = m[1][1].mul_add(m[2][2], -(m[1][2] * m[2][1]));
        let minor1 = m[1][0].mul_add(m[2][2], -(m[1][2] * m[2][0]));
        let minor2 = m[1][0].mul_add(m[2][1], -(m[1][1] * m[2][0]));
        m[0][0].mul_add(minor0, m[0][2].mul_add(minor2, -(m[0][1] * minor1)))
    }

    /// The map that carries surface normals: the cofactor matrix (the inverse transpose up to a
    /// positive factor; normals are normalized after it).
    #[must_use]
    pub fn normal_matrix(&self) -> [[f64; 3]; 3] {
        let m = &self.matrix;
        let c = |r0: usize, r1: usize, c0: usize, c1: usize| {
            m[r0][c0].mul_add(m[r1][c1], -(m[r0][c1] * m[r1][c0]))
        };
        let sign = if self.determinant() < 0.0 { -1.0 } else { 1.0 };
        [
            [
                sign * c(1, 2, 1, 2),
                -sign * c(1, 2, 0, 2),
                sign * c(1, 2, 0, 1),
            ],
            [
                -sign * c(0, 2, 1, 2),
                sign * c(0, 2, 0, 2),
                -sign * c(0, 2, 0, 1),
            ],
            [
                sign * c(0, 1, 1, 2),
                -sign * c(0, 1, 0, 2),
                sign * c(0, 1, 0, 1),
            ],
        ]
    }

    /// An upper bound of how much the map stretches any length: the largest column length when
    /// the columns are orthogonal (a rotation times a scale), the Frobenius norm otherwise.
    #[must_use]
    pub fn stretch(&self) -> f64 {
        let column = |j: usize| Vec3::new(self.matrix[0][j], self.matrix[1][j], self.matrix[2][j]);
        let (a, b, c) = (column(0), column(1), column(2));
        let (la, lb, lc) = (a.dot(a), b.dot(b), c.dot(c));
        let largest = la.max(lb).max(lc);
        let tolerance = 1.0e-9 * largest;
        let orthogonal = a.dot(b).abs() <= tolerance
            && a.dot(c).abs() <= tolerance
            && b.dot(c).abs() <= tolerance;
        if orthogonal {
            largest.sqrt()
        } else {
            (la + lb + lc).sqrt()
        }
    }
}

impl Default for Affine {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// One row of a matrix times a vector.
#[allow(clippy::inline_always)] // Compiled for the kernels that call it: see `dispatch!`.
#[inline(always)]
const fn row(row: [f64; 3], vector: Vec3) -> f64 {
    row[0].mul_add(vector.x, row[1].mul_add(vector.y, row[2] * vector.z))
}

/// `a · b`.
fn multiply(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0; 3]; 3];
    for (i, out_row) in out.iter_mut().enumerate() {
        for (j, entry) in out_row.iter_mut().enumerate() {
            *entry = a[i][0].mul_add(b[0][j], a[i][1].mul_add(b[1][j], a[i][2] * b[2][j]));
        }
    }
    out
}

/// The normal matrix applied to `normal`, normalized.
#[allow(clippy::inline_always)] // Compiled for the kernels that call it: see `dispatch!`.
#[inline(always)]
pub(super) fn transform_normal(matrix: &[[f64; 3]; 3], normal: Vec3) -> Option<Vec3> {
    Vec3::new(
        row(matrix[0], normal),
        row(matrix[1], normal),
        row(matrix[2], normal),
    )
    .normalized()
}
