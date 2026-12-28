//! Projections: the one transform family for local cell geometry.
//!
//! A [`Projection`] maps local coordinates (a grid, a recorded picture, an item on a
//! plane, a painting or event context) to root coordinates: one value for painting,
//! input routing and metadata. It maps a point `p` to `M·(p − pre) + post`, where `M`
//! is a 3x3 homogeneous matrix stored in row-major order and normalised, and `pre` (a
//! pivot) and `post` (an offset) are exact translations kept outside the matrix, so
//! placing a pivot or composing with whole-cell offsets ([`Projection::offset_by`],
//! [`Projection::child`]) never rounds. The [`ProjectionClass`] is the simplest class
//! that represents the whole map exactly. Consumers branch on the class rather than on
//! matrix entries, so integer translation stays a cell offset
//! ([`Projection::translation`]) and uniform scale stays a zoom.
//!
//! All arithmetic is `f64` with no platform math library: rotation uses `libm`, and
//! the remaining operations are IEEE basic operations and fused multiply-adds, which
//! round identically on every system.
//!
//! Every constructor validates against [`ProjectionLimits`] (finite, invertible and
//! inside explicit coefficient budgets); [`Projection::validate`] rechecks a
//! transform against a caller's tighter budget.

use crate::geometry::Rect;
use crate::semantic::ProjectedBounds;

/// The simplest class that represents a projection exactly, ordered from the most
/// to the least specific.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProjectionClass {
    /// A translation by whole cells: `(x + dx, y + dy)` with integral `dx`, `dy`.
    IntegerTranslate,
    /// A positive uniform scale followed by any translation: `(s·x + dx, s·y + dy)`.
    UniformScale,
    /// Any invertible 2x3 affine map (rotation, skew, flips, non-uniform scale).
    Affine,
    /// A 3x3 homography with a perspective row; points can fall behind its horizon.
    Projective,
}

/// Explicit budgets a projection must fit. Coefficients are those of the
/// normalised matrix `[a b c; d e f; g h i]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProjectionLimits {
    /// Largest magnitude of the translation terms `c` and `f`.
    pub max_translation: f64,
    /// Largest magnitude of the linear terms `a`, `b`, `d` and `e`.
    pub max_linear: f64,
    /// Largest magnitude of the perspective terms `g` and `h`.
    pub max_perspective: f64,
    /// Smallest magnitude of the matrix determinant; smaller is treated as singular.
    pub min_determinant: f64,
}

impl ProjectionLimits {
    /// Budgets every constructor applies: a billion cells of translation, a
    /// million-fold scale, and a determinant of at least `1e-12`.
    pub const DEFAULT: Self = Self {
        max_translation: 1.0e9,
        max_linear: 1.0e6,
        max_perspective: 1.0e3,
        min_determinant: 1.0e-12,
    };

    fn is_valid(&self) -> bool {
        [self.max_translation, self.max_linear, self.max_perspective]
            .iter()
            .all(|limit| limit.is_finite() && *limit > 0.0)
            && self.min_determinant.is_finite()
            && self.min_determinant > 0.0
    }
}

impl Default for ProjectionLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Why a projection was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionError {
    /// A coefficient or input is NaN or infinite.
    NonFinite,
    /// The matrix is singular or its determinant is under the budget.
    NotInvertible,
    /// A translation term exceeds the budget.
    TranslationOutOfRange,
    /// A linear term exceeds the budget.
    LinearOutOfRange,
    /// A perspective term exceeds the budget.
    PerspectiveOutOfRange,
    /// The limits themselves are not finite and positive.
    InvalidLimits,
    /// A quad has collinear corners, so no homography maps it.
    DegenerateQuad,
    /// The mapping between two quads passes through the horizon.
    Folded,
}

impl std::fmt::Display for ProjectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NonFinite => "projection is not finite",
            Self::NotInvertible => "projection is not invertible",
            Self::TranslationOutOfRange => "projection translation exceeds its limit",
            Self::LinearOutOfRange => "projection scale exceeds its limit",
            Self::PerspectiveOutOfRange => "projection perspective exceeds its limit",
            Self::InvalidLimits => "projection limits are not finite and positive",
            Self::DegenerateQuad => "quad corners are collinear",
            Self::Folded => "quad mapping passes through the horizon",
        })
    }
}

impl std::error::Error for ProjectionError {}

/// Four corners in order: top-left, top-right, bottom-right, bottom-left of the
/// source rectangle (the order is kept, whatever the projection does to it).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quad {
    /// Corner coordinates.
    pub corners: [[f64; 2]; 4],
}

impl Quad {
    /// The corners of an axis-aligned rectangle at `origin` with `size`.
    #[must_use]
    pub fn from_rect(origin: [f64; 2], size: [f64; 2]) -> Self {
        let [x, y] = origin;
        let right = x + size[0];
        let bottom = y + size[1];
        Self {
            corners: [[x, y], [right, y], [right, bottom], [x, bottom]],
        }
    }

    /// The corners of a cell rectangle.
    #[must_use]
    pub fn from_cell_rect(rect: Rect) -> Self {
        Self::from_rect(
            [f64::from(rect.x), f64::from(rect.y)],
            [f64::from(rect.width), f64::from(rect.height)],
        )
    }

    /// The axis-aligned bounds of the corners.
    #[must_use]
    pub fn bounds(&self) -> ProjectedBounds {
        let mut min = self.corners[0];
        let mut max = self.corners[0];
        for corner in &self.corners[1..] {
            for axis in 0..2 {
                min[axis] = min[axis].min(corner[axis]);
                max[axis] = max[axis].max(corner[axis]);
            }
        }
        ProjectedBounds { min, max }
    }
}

/// A validated local-to-root transform; see the module documentation.
///
/// Equality compares the map, not its encoding: two projections are equal when their
/// classes and whole matrices ([`Self::matrix`]) are, however they were built (an
/// [`Self::offset`] equals the [`Self::translate`] by the same whole cells).
#[derive(Debug, Clone, Copy)]
pub struct Projection {
    /// The normalised matrix applied between the exact translations.
    matrix: [f64; 9],
    /// The class of `matrix` alone: the formula that evaluates it.
    kernel: ProjectionClass,
    /// The class of the whole map.
    class: ProjectionClass,
    /// Exact pivot subtracted before `matrix`.
    pre: [f64; 2],
    /// Exact offset added after `matrix`.
    post: [f64; 2],
}

impl PartialEq for Projection {
    // Exact comparisons: equal maps have identical normalised matrices.
    #[allow(clippy::float_cmp)]
    fn eq(&self, other: &Self) -> bool {
        if self.class != other.class {
            return false;
        }
        let same_encoding = self.matrix == other.matrix
            && self.kernel == other.kernel
            && self.pre == other.pre
            && self.post == other.post;
        same_encoding || self.matrix() == other.matrix()
    }
}

impl Default for Projection {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Projection {
    /// The identity transform.
    pub const IDENTITY: Self = Self {
        matrix: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
        kernel: ProjectionClass::IntegerTranslate,
        class: ProjectionClass::IntegerTranslate,
        pre: [0.0, 0.0],
        post: [0.0, 0.0],
    };

    /// A projection without pivot or offset.
    const fn plain(matrix: [f64; 9], class: ProjectionClass) -> Self {
        Self {
            matrix,
            kernel: class,
            class,
            pre: [0.0, 0.0],
            post: [0.0, 0.0],
        }
    }

    /// `matrix` between the exact translations `pre` and `post`, classified as a whole.
    fn with_parts(
        matrix: [f64; 9],
        kernel: ProjectionClass,
        pre: [f64; 2],
        post: [f64; 2],
    ) -> Self {
        let mut projection = Self {
            matrix,
            kernel,
            class: kernel,
            pre,
            post,
        };
        if projection.has_parts() {
            projection.class = classify(&projection.matrix());
        }
        projection
    }

    // Exact comparisons: only exact zeros leave a projection without parts.
    #[allow(clippy::float_cmp)]
    fn has_parts(&self) -> bool {
        self.pre != [0.0, 0.0] || self.post != [0.0, 0.0]
    }

    /// A translation by whole cells, `(x + dx, y + dy)`, kept exact: the integer
    /// translation class every painting and event context uses. Infallible: whole
    /// numbers are finite and the map is invertible.
    // Whole cells inside 2^53 convert exactly; farther ones to the nearest whole number.
    #[allow(clippy::cast_precision_loss)]
    #[must_use]
    pub const fn offset(dx: i64, dy: i64) -> Self {
        Self {
            post: [dx as f64, dy as f64],
            ..Self::IDENTITY
        }
    }

    /// This projection followed by a translation by whole cells: its image moves by
    /// `(dx, dy)`. Exact (the offset is kept outside the matrix) and never changes the
    /// class.
    // Whole cells inside 2^53 convert exactly; farther ones to the nearest whole number.
    #[allow(clippy::cast_precision_loss)]
    #[must_use]
    pub fn offset_by(&self, dx: i64, dy: i64) -> Self {
        let mut projection = *self;
        projection.post = [self.post[0] + dx as f64, self.post[1] + dy as f64];
        projection
    }

    /// The projection of a child placed at whole cells `(dx, dy)` in this projection's
    /// local coordinates: a translation by `(dx, dy)` followed by this projection. Exact
    /// (the translation joins the pivot) and never changes the class.
    // Whole cells inside 2^53 convert exactly; farther ones to the nearest whole number.
    #[allow(clippy::cast_precision_loss)]
    #[must_use]
    pub fn child(&self, dx: i64, dy: i64) -> Self {
        let mut projection = *self;
        projection.pre = [self.pre[0] - dx as f64, self.pre[1] - dy as f64];
        projection
    }

    /// Scale uniformly by `scale` about the pivot `from`, which lands on `to`:
    /// `(p − from)·scale + to`, evaluated in exactly that order (a camera centred on world
    /// point `from` drawn at screen point `to`).
    ///
    /// # Errors
    ///
    /// Returns an error for a non-finite pivot or target, a zero, non-finite or
    /// out-of-budget scale, or a map outside [`ProjectionLimits::DEFAULT`].
    pub fn scale_from(scale: f64, from: [f64; 2], to: [f64; 2]) -> Result<Self, ProjectionError> {
        if !is_finite(from) {
            return Err(ProjectionError::NonFinite);
        }
        let kernel = Self::from_affine([scale, 0.0, to[0], 0.0, scale, to[1]])?;
        let projection = Self::with_parts(kernel.matrix, kernel.kernel, from, [0.0, 0.0]);
        check(&projection.matrix(), &ProjectionLimits::DEFAULT)?;
        Ok(projection)
    }

    /// The whole cells of an integer translation (`None` for any other class): what a
    /// consumer's fast path adds to cell coordinates.
    #[must_use]
    pub fn translation(&self) -> Option<[i64; 2]> {
        if self.class != ProjectionClass::IntegerTranslate {
            return None;
        }
        let m = self.matrix();
        Some([whole(m[2])?, whole(m[5])?])
    }

    /// Validate a row-major 3x3 matrix `[a b c; d e f; g h i]` against `limits`.
    ///
    /// Points map to `((a·x + b·y + c) / w, (d·x + e·y + f) / w)` with
    /// `w = g·x + h·y + i`; a point is in front of the horizon when `w > 0`, so the
    /// sign of the caller's matrix decides which side is visible. Without a
    /// perspective row the matrix is scaled so `i = 1`.
    ///
    /// # Errors
    ///
    /// Returns the first budget the matrix fails; see [`ProjectionError`].
    pub fn from_matrix_within(
        matrix: [f64; 9],
        limits: &ProjectionLimits,
    ) -> Result<Self, ProjectionError> {
        let matrix = normalize(matrix)?;
        check(&matrix, limits)?;
        Ok(Self::plain(matrix, classify(&matrix)))
    }

    /// [`Self::from_matrix_within`] with [`ProjectionLimits::DEFAULT`].
    ///
    /// # Errors
    ///
    /// Returns the first budget the matrix fails; see [`ProjectionError`].
    pub fn from_matrix(matrix: [f64; 9]) -> Result<Self, ProjectionError> {
        Self::from_matrix_within(matrix, &ProjectionLimits::DEFAULT)
    }

    /// An affine map from its 2x3 coefficients `[a b c; d e f]`.
    ///
    /// # Errors
    ///
    /// Returns the first budget the map fails; see [`ProjectionError`].
    pub fn from_affine(affine: [f64; 6]) -> Result<Self, ProjectionError> {
        Self::from_matrix([
            affine[0], affine[1], affine[2], affine[3], affine[4], affine[5], 0.0, 0.0, 1.0,
        ])
    }

    /// Translate by `(dx, dy)`.
    ///
    /// # Errors
    ///
    /// Returns an error for a non-finite or out-of-budget offset.
    pub fn translate(dx: f64, dy: f64) -> Result<Self, ProjectionError> {
        Self::from_affine([1.0, 0.0, dx, 0.0, 1.0, dy])
    }

    /// Scale uniformly by `scale` about the origin.
    ///
    /// # Errors
    ///
    /// Returns an error for a zero, non-finite or out-of-budget scale.
    pub fn scale(scale: f64) -> Result<Self, ProjectionError> {
        Self::scale_xy(scale, scale)
    }

    /// Scale each axis about the origin.
    ///
    /// # Errors
    ///
    /// Returns an error for a zero, non-finite or out-of-budget scale.
    pub fn scale_xy(sx: f64, sy: f64) -> Result<Self, ProjectionError> {
        Self::from_affine([sx, 0.0, 0.0, 0.0, sy, 0.0])
    }

    /// Scale uniformly by `scale` about `center`, which stays fixed.
    ///
    /// # Errors
    ///
    /// Returns an error for a zero, non-finite or out-of-budget scale.
    pub fn scale_about(scale: f64, center: [f64; 2]) -> Result<Self, ProjectionError> {
        let [cx, cy] = center;
        Self::from_affine([
            scale,
            0.0,
            scale.mul_add(-cx, cx),
            0.0,
            scale,
            scale.mul_add(-cy, cy),
        ])
    }

    /// Rotate by `radians` about the origin (from +x toward +y, which is clockwise
    /// on a terminal whose rows grow downward). Uses `libm` for determinism.
    ///
    /// # Errors
    ///
    /// Returns an error for a non-finite angle.
    pub fn rotate(radians: f64) -> Result<Self, ProjectionError> {
        if !radians.is_finite() {
            return Err(ProjectionError::NonFinite);
        }
        let (sin, cos) = (libm::sin(radians), libm::cos(radians));
        Self::from_affine([cos, -sin, 0.0, sin, cos, 0.0])
    }

    /// Skew by shear factors: `x' = x + kx·y` and `y' = y + ky·x`.
    ///
    /// # Errors
    ///
    /// Returns an error when `kx·ky = 1` (singular) or a factor is out of budget.
    pub fn skew(kx: f64, ky: f64) -> Result<Self, ProjectionError> {
        Self::from_affine([1.0, kx, 0.0, ky, 1.0, 0.0])
    }

    /// The homography taking each corner of `from` to the same corner of `to`.
    ///
    /// Parallelograms map affinely (no perspective row). The sign is chosen so the
    /// corners of `from` lie in front of the horizon.
    ///
    /// # Errors
    ///
    /// [`ProjectionError::DegenerateQuad`] when either quad has three collinear
    /// corners, [`ProjectionError::Folded`] when the mapping sends part of `from`
    /// behind the horizon, or a budget error for the resulting matrix.
    pub fn quad_to_quad(from: Quad, to: Quad) -> Result<Self, ProjectionError> {
        let source = unit_square_to(&from)?;
        let target = unit_square_to(&to)?;
        let source_det = determinant(&source);
        if source_det == 0.0 || !source_det.is_finite() {
            return Err(ProjectionError::DegenerateQuad);
        }
        let inverse = adjugate(&source).map(|value| value / source_det);
        let mut matrix = multiply(&target, &inverse);
        let w = from
            .corners
            .map(|[x, y]| matrix[6].mul_add(x, matrix[7].mul_add(y, matrix[8])));
        if w.iter().all(|w| *w < 0.0) {
            matrix = matrix.map(|value| -value);
        } else if !w.iter().all(|w| *w > 0.0) {
            return Err(ProjectionError::Folded);
        }
        Self::from_matrix(matrix)
    }

    /// The normalised row-major matrix `[a b c; d e f; g h i]` of the whole map, pivot
    /// and offset included (computed for a projection that has them, so it may round).
    #[must_use]
    pub fn matrix(&self) -> [f64; 9] {
        if !self.has_parts() {
            return self.matrix;
        }
        let [px, py] = self.pre;
        let [qx, qy] = self.post;
        let pivoted = multiply(&self.matrix, &[1.0, 0.0, -px, 0.0, 1.0, -py, 0.0, 0.0, 1.0]);
        let combined = multiply(&[1.0, 0.0, qx, 0.0, 1.0, qy, 0.0, 0.0, 1.0], &pivoted);
        normalize(combined).unwrap_or(combined)
    }

    /// The simplest class that represents this transform exactly.
    #[must_use]
    pub const fn class(&self) -> ProjectionClass {
        self.class
    }

    /// Recheck against `limits` (for example a tighter budget than the default).
    ///
    /// # Errors
    ///
    /// Returns the first budget the transform fails.
    pub fn validate(&self, limits: &ProjectionLimits) -> Result<(), ProjectionError> {
        check(&self.matrix(), limits)
    }

    /// `self` followed by `next`, validated with [`ProjectionLimits::DEFAULT`].
    ///
    /// # Errors
    ///
    /// Returns an error when the composition leaves the budget.
    pub fn then(&self, next: &Self) -> Result<Self, ProjectionError> {
        self.then_within(next, &ProjectionLimits::DEFAULT)
    }

    /// `self` followed by `next`, validated against `limits`. The result reports
    /// the simplest class its matrix has exactly, and has no pivot or offset (use
    /// [`Self::offset_by`] and [`Self::child`] to compose whole cells exactly).
    ///
    /// # Errors
    ///
    /// Returns an error when the composition leaves the budget.
    pub fn then_within(
        &self,
        next: &Self,
        limits: &ProjectionLimits,
    ) -> Result<Self, ProjectionError> {
        Self::from_matrix_within(multiply(&next.matrix(), &self.matrix()), limits)
    }

    /// The inverse transform, validated with [`ProjectionLimits::DEFAULT`].
    ///
    /// # Errors
    ///
    /// Returns an error when the inverse leaves the budget.
    pub fn inverse(&self) -> Result<Self, ProjectionError> {
        self.inverse_within(&ProjectionLimits::DEFAULT)
    }

    /// The inverse transform, validated against `limits`. Its visible side is the
    /// image of this transform's visible side. The pivot and offset swap places, so
    /// they stay exact.
    ///
    /// # Errors
    ///
    /// Returns an error when the inverse leaves the budget.
    pub fn inverse_within(&self, limits: &ProjectionLimits) -> Result<Self, ProjectionError> {
        let m = &self.matrix;
        let inverse = match self.kernel {
            ProjectionClass::IntegerTranslate => [1.0, 0.0, -m[2], 0.0, 1.0, -m[5], 0.0, 0.0, 1.0],
            ProjectionClass::UniformScale => {
                let scale = m[0];
                [
                    1.0 / scale,
                    0.0,
                    -m[2] / scale,
                    0.0,
                    1.0 / scale,
                    -m[5] / scale,
                    0.0,
                    0.0,
                    1.0,
                ]
            }
            ProjectionClass::Affine | ProjectionClass::Projective => {
                let det = determinant(m);
                adjugate(m).map(|value| value / det)
            }
        };
        if !self.has_parts() {
            return Self::from_matrix_within(inverse, limits);
        }
        // The budget is the whole map's: near its horizon the matrix between the pivot and the
        // offset can exceed it alone.
        let matrix = normalize(inverse)?;
        let inverse = Self::with_parts(matrix, classify(&matrix), self.post, self.pre);
        check(&inverse.matrix(), limits)?;
        Ok(inverse)
    }

    /// Map a local point to root coordinates.
    ///
    /// `None` when the point is not finite, lies on or behind the horizon, or
    /// overflows.
    #[must_use]
    pub fn project(&self, local: [f64; 2]) -> Option<[f64; 2]> {
        if !is_finite(local) {
            return None;
        }
        if self.kernel == ProjectionClass::Projective {
            let m = &self.matrix;
            let (x, y) = (local[0] - self.pre[0], local[1] - self.pre[1]);
            let w = m[6].mul_add(x, m[7].mul_add(y, m[8]));
            if w.is_nan() || w <= 0.0 {
                return None;
            }
        }
        Some(self.apply(local)).filter(|root| is_finite(*root))
    }

    /// Map a root point back to local coordinates.
    ///
    /// `None` when the point is not finite, has no preimage in front of the
    /// horizon, or overflows.
    #[must_use]
    pub fn unproject(&self, root: [f64; 2]) -> Option<[f64; 2]> {
        Inverse::new(self).unproject(root)
    }

    /// [`Self::unproject`] of a row of points, each at `x` of its index and `y`.
    pub(crate) fn unproject_row(
        &self,
        x: impl Fn(usize) -> f64,
        y: f64,
        out: &mut [Option<[f64; 2]>],
    ) {
        unproject_row(&Inverse::new(self), x, y, out);
    }

    /// The forward formula with no checks: callers that validate inputs and
    /// results themselves (or need the exact legacy arithmetic) use this.
    ///
    /// The pivot is subtracted first; then the matrix's integer translation adds,
    /// uniform scale is one fused multiply-add per axis, affine is two, and a
    /// homography divides by `w` whatever its sign; then the offset is added (as
    /// `− (0 − post)`, which keeps a `−0` result when there is no offset, so a
    /// projection without parts evaluates exactly the matrix formula).
    #[must_use]
    pub fn apply(&self, local: [f64; 2]) -> [f64; 2] {
        let [x, y] = self.kernel_apply([local[0] - self.pre[0], local[1] - self.pre[1]]);
        [x - (0.0 - self.post[0]), y - (0.0 - self.post[1])]
    }

    fn kernel_apply(&self, local: [f64; 2]) -> [f64; 2] {
        let m = &self.matrix;
        let [x, y] = local;
        match self.kernel {
            ProjectionClass::IntegerTranslate => [x + m[2], y + m[5]],
            ProjectionClass::UniformScale => [x.mul_add(m[0], m[2]), y.mul_add(m[0], m[5])],
            ProjectionClass::Affine => [
                m[0].mul_add(x, m[1].mul_add(y, m[2])),
                m[3].mul_add(x, m[4].mul_add(y, m[5])),
            ],
            ProjectionClass::Projective => {
                let w = m[6].mul_add(x, m[7].mul_add(y, m[8]));
                [
                    m[0].mul_add(x, m[1].mul_add(y, m[2])) / w,
                    m[3].mul_add(x, m[4].mul_add(y, m[5])) / w,
                ]
            }
        }
    }

    /// The inverse formula with no checks; uniform scale divides by the scale
    /// rather than multiplying by its reciprocal, so it round-trips grid cells.
    /// A homography divides by its inverse `w` whatever its sign. The offset is
    /// subtracted first and the pivot added last, as [`Self::apply`] mirrored.
    #[must_use]
    pub fn apply_inverse(&self, root: [f64; 2]) -> [f64; 2] {
        Inverse::new(self).apply(root)
    }

    /// Project the rectangle at `origin` with `size` to a quad.
    ///
    /// `None` when any corner fails [`Self::project`]. Because `w` is affine over
    /// the rectangle, corners in front mean the whole rectangle is, so the quad's
    /// [`Quad::bounds`] contain the image of every point inside.
    #[must_use]
    pub fn project_rect(&self, origin: [f64; 2], size: [f64; 2]) -> Option<Quad> {
        self.project_quad(Quad::from_rect(origin, size))
    }

    /// Project a cell rectangle to a quad; see [`Self::project_rect`].
    #[must_use]
    pub fn project_cell_rect(&self, rect: Rect) -> Option<Quad> {
        self.project_quad(Quad::from_cell_rect(rect))
    }

    /// Project each corner of `quad`; `None` when any corner fails.
    #[must_use]
    pub fn project_quad(&self, quad: Quad) -> Option<Quad> {
        let [a, b, c, d] = quad.corners;
        Some(Quad {
            corners: [
                self.project(a)?,
                self.project(b)?,
                self.project(c)?,
                self.project(d)?,
            ],
        })
    }

    /// A positive uniform scale and translation without validation, for callers
    /// that have already bounded both (grid transforms).
    pub(crate) fn uniform_unchecked(scale: f64, translate: [f64; 2]) -> Self {
        let matrix = [
            scale,
            0.0,
            translate[0],
            0.0,
            scale,
            translate[1],
            0.0,
            0.0,
            1.0,
        ];
        Self::plain(matrix, classify(&matrix))
    }
}

/// `value` as a whole number, when it is one far inside `i64`.
// Exact comparison: only whole numbers qualify; the range check makes the cast exact.
#[allow(clippy::float_cmp, clippy::cast_possible_truncation)]
fn whole(value: f64) -> Option<i64> {
    (value.is_finite() && value.trunc() == value && value.abs() < 9.0e15).then_some(value as i64)
}

#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
const fn is_finite(point: [f64; 2]) -> bool {
    point[0].is_finite() && point[1].is_finite()
}

/// Scale the matrix so affine maps have `i = 1` and homographies have `|i| = 1`
/// (or, with `i = 0`, a largest entry of magnitude 1), keeping the sign of `w`.
// Exact comparisons: only an exact zero perspective row or unit `i` may skip work.
#[allow(clippy::float_cmp)]
fn normalize(matrix: [f64; 9]) -> Result<[f64; 9], ProjectionError> {
    if !matrix.iter().all(|value| value.is_finite()) {
        return Err(ProjectionError::NonFinite);
    }
    let divisor = if matrix[6] == 0.0 && matrix[7] == 0.0 {
        matrix[8]
    } else if matrix[8] != 0.0 {
        matrix[8].abs()
    } else {
        matrix
            .iter()
            .fold(0.0_f64, |max, value| max.max(value.abs()))
    };
    if divisor == 0.0 {
        return Err(ProjectionError::NotInvertible);
    }
    let mut matrix = if divisor == 1.0 {
        matrix
    } else {
        matrix.map(|value| value / divisor)
    };
    // Canonical zeros, so equal transforms compare and classify alike.
    for value in &mut matrix {
        if *value == 0.0 {
            *value = 0.0;
        }
    }
    if !matrix.iter().all(|value| value.is_finite()) {
        return Err(ProjectionError::NonFinite);
    }
    Ok(matrix)
}

fn check(matrix: &[f64; 9], limits: &ProjectionLimits) -> Result<(), ProjectionError> {
    if !limits.is_valid() {
        return Err(ProjectionError::InvalidLimits);
    }
    if !matrix.iter().all(|value| value.is_finite()) {
        return Err(ProjectionError::NonFinite);
    }
    let within = |indices: &[usize], limit: f64| indices.iter().all(|i| matrix[*i].abs() <= limit);
    if !within(&[2, 5], limits.max_translation) {
        return Err(ProjectionError::TranslationOutOfRange);
    }
    if !within(&[0, 1, 3, 4], limits.max_linear) {
        return Err(ProjectionError::LinearOutOfRange);
    }
    if !within(&[6, 7], limits.max_perspective) {
        return Err(ProjectionError::PerspectiveOutOfRange);
    }
    let det = determinant(matrix);
    if !det.is_finite() || det.abs() < limits.min_determinant {
        return Err(ProjectionError::NotInvertible);
    }
    Ok(())
}

// A class is reported only when the matrix has its shape exactly.
#[allow(clippy::float_cmp)]
fn classify(m: &[f64; 9]) -> ProjectionClass {
    if m[6] != 0.0 || m[7] != 0.0 {
        return ProjectionClass::Projective;
    }
    if m[1] != 0.0 || m[3] != 0.0 || m[0] != m[4] || m[0] <= 0.0 {
        return ProjectionClass::Affine;
    }
    if m[0] == 1.0 && m[2] == m[2].trunc() && m[5] == m[5].trunc() {
        ProjectionClass::IntegerTranslate
    } else {
        ProjectionClass::UniformScale
    }
}

fn multiply(a: &[f64; 9], b: &[f64; 9]) -> [f64; 9] {
    let mut out = [0.0; 9];
    for row in 0..3 {
        for column in 0..3 {
            out[row * 3 + column] = dot(
                [a[row * 3], a[row * 3 + 1], a[row * 3 + 2]],
                [b[column], b[3 + column], b[6 + column]],
            );
        }
    }
    out
}

/// A projection's inverse with what every point shares worked out once.
struct Inverse {
    kernel: ProjectionClass,
    matrix: [f64; 9],
    post: [f64; 2],
    pre: [f64; 2],
    /// The adjugate of a homography's matrix.
    adjugate: [f64; 9],
    /// The determinant of an affine map or homography.
    determinant: f64,
}

impl Inverse {
    fn new(projection: &Projection) -> Self {
        let m = &projection.matrix;
        let (adjugate, determinant) = match projection.kernel {
            ProjectionClass::IntegerTranslate | ProjectionClass::UniformScale => ([0.0; 9], 1.0),
            ProjectionClass::Affine => ([0.0; 9], difference_of_products(m[0], m[4], m[1], m[3])),
            ProjectionClass::Projective => (adjugate(m), determinant(m)),
        };
        Self {
            kernel: projection.kernel,
            matrix: *m,
            post: projection.post,
            pre: projection.pre,
            adjugate,
            determinant,
        }
    }

    /// [`Projection::unproject`].
    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    fn unproject(&self, root: [f64; 2]) -> Option<[f64; 2]> {
        if !is_finite(root) {
            return None;
        }
        if self.kernel == ProjectionClass::Projective {
            let w = self.w([root[0] - self.post[0], root[1] - self.post[1]]);
            // The local point's forward w is det / w: it must be positive.
            if w == 0.0 || (w > 0.0) != (self.determinant > 0.0) {
                return None;
            }
        }
        Some(self.apply(root)).filter(|local| is_finite(*local))
    }

    /// [`Projection::apply_inverse`].
    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    fn apply(&self, root: [f64; 2]) -> [f64; 2] {
        let [x, y] = self.kernel([root[0] - self.post[0], root[1] - self.post[1]]);
        [x - (0.0 - self.pre[0]), y - (0.0 - self.pre[1])]
    }

    /// A homography's inverse `w`.
    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    const fn w(&self, [x, y]: [f64; 2]) -> f64 {
        let adj = &self.adjugate;
        adj[6].mul_add(x, adj[7].mul_add(y, adj[8]))
    }

    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    fn kernel(&self, [x, y]: [f64; 2]) -> [f64; 2] {
        let m = &self.matrix;
        match self.kernel {
            ProjectionClass::IntegerTranslate => [x - m[2], y - m[5]],
            ProjectionClass::UniformScale => [(x - m[2]) / m[0], (y - m[5]) / m[0]],
            ProjectionClass::Affine => {
                let (dx, dy) = (x - m[2], y - m[5]);
                [
                    difference_of_products(m[4], dx, m[1], dy) / self.determinant,
                    difference_of_products(m[0], dy, m[3], dx) / self.determinant,
                ]
            }
            ProjectionClass::Projective => {
                let adj = &self.adjugate;
                let w = self.w([x, y]);
                [
                    adj[0].mul_add(x, adj[1].mul_add(y, adj[2])) / w,
                    adj[3].mul_add(x, adj[4].mul_add(y, adj[5])) / w,
                ]
            }
        }
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// [`Projection::unproject_row`].
    fn unproject_row<F: Fn(usize) -> f64>(
        inverse: &Inverse,
        x: F,
        y: f64,
        out: &mut [Option<[f64; 2]>],
    ) {
        for (i, out) in out.iter_mut().enumerate() {
            *out = inverse.unproject([x(i), y]);
        }
    }
}

/// `a·b + c·d + e·f` with fused multiply-adds (one rounding per step, the same on
/// every system). Exact zeros stay exact, so affine rows stay affine.
fn dot(row: [f64; 3], column: [f64; 3]) -> f64 {
    row[0].mul_add(column[0], row[1].mul_add(column[1], row[2] * column[2]))
}

/// `a·b - c·d` with one fused multiply-add.
#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn difference_of_products(a: f64, b: f64, c: f64, d: f64) -> f64 {
    a.mul_add(b, -(c * d))
}

/// Expanded along the first row with the adjugate's first column, so an affine
/// matrix's determinant is bit-identical to its adjugate's `i` term.
fn determinant(m: &[f64; 9]) -> f64 {
    let adj = adjugate(m);
    dot([m[0], m[1], m[2]], [adj[0], adj[3], adj[6]])
}

/// The transposed cofactor matrix: `m · adjugate(m) = det(m) · I`.
fn adjugate(m: &[f64; 9]) -> [f64; 9] {
    let cofactor = difference_of_products;
    [
        cofactor(m[4], m[8], m[5], m[7]),
        cofactor(m[2], m[7], m[1], m[8]),
        cofactor(m[1], m[5], m[2], m[4]),
        cofactor(m[5], m[6], m[3], m[8]),
        cofactor(m[0], m[8], m[2], m[6]),
        cofactor(m[2], m[3], m[0], m[5]),
        cofactor(m[3], m[7], m[4], m[6]),
        cofactor(m[1], m[6], m[0], m[7]),
        cofactor(m[0], m[4], m[1], m[3]),
    ]
}

/// The homography taking the unit square's corners `(0,0) (1,0) (1,1) (0,1)` to
/// `quad`'s corners in order (Heckbert's construction).
fn unit_square_to(quad: &Quad) -> Result<[f64; 9], ProjectionError> {
    if !quad.corners.iter().all(|corner| is_finite(*corner)) {
        return Err(ProjectionError::NonFinite);
    }
    let [[x0, y0], [x1, y1], [x2, y2], [x3, y3]] = quad.corners;
    let sx = x0 - x1 + x2 - x3;
    let sy = y0 - y1 + y2 - y3;
    let matrix = if sx == 0.0 && sy == 0.0 {
        [x1 - x0, x3 - x0, x0, y1 - y0, y3 - y0, y0, 0.0, 0.0, 1.0]
    } else {
        let (dx1, dx2) = (x1 - x2, x3 - x2);
        let (dy1, dy2) = (y1 - y2, y3 - y2);
        let den = difference_of_products(dx1, dy2, dx2, dy1);
        if den == 0.0 {
            return Err(ProjectionError::DegenerateQuad);
        }
        let g = difference_of_products(sx, dy2, dx2, sy) / den;
        let h = difference_of_products(dx1, sy, sx, dy1) / den;
        [
            g.mul_add(x1, x1 - x0),
            h.mul_add(x3, x3 - x0),
            x0,
            g.mul_add(y1, y1 - y0),
            h.mul_add(y3, y3 - y0),
            y0,
            g,
            h,
            1.0,
        ]
    };
    let det = determinant(&matrix);
    if det == 0.0 || !det.is_finite() {
        return Err(ProjectionError::DegenerateQuad);
    }
    Ok(matrix)
}

#[cfg(test)]
mod tests;
