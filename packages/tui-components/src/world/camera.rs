//! The camera: where the viewer stands and looks, and the lens that maps camera space to a
//! viewport's cells.

use bmux_tui::geometry::Size;

use super::space::Vec3;

/// The narrowest field of view a camera keeps (1°), in radians.
pub const MIN_FOV: f64 = 1.0 * std::f64::consts::PI / 180.0;
/// The widest field of view a camera keeps (170°), in radians.
pub const MAX_FOV: f64 = 170.0 * std::f64::consts::PI / 180.0;
/// The nearest near distance a camera keeps.
pub const MIN_NEAR: f64 = 1.0e-3;

/// A perspective camera: an eye looking at a target, with an up direction, a vertical field of
/// view and near and far distances along the view direction.
///
/// Values are kept as given; everything that uses a camera reads it through
/// [`Self::sanitized`], which clamps the field of view to [`MIN_FOV`]..=[`MAX_FOV`], `near` to
/// at least [`MIN_NEAR`] and `far` to beyond `near`.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Camera {
    /// Where the viewer is.
    pub eye: Vec3,
    /// The point the viewer looks at.
    pub target: Vec3,
    /// The world direction that is up on screen (projected onto the view plane).
    pub up: Vec3,
    /// The vertical field of view, in radians.
    pub fov_y: f64,
    /// Nothing nearer than this distance along the view direction is drawn.
    pub near: f64,
    /// Nothing farther than this distance along the view direction is drawn.
    pub far: f64,
}

impl Camera {
    /// The default vertical field of view: 50°.
    pub const DEFAULT_FOV: f64 = 50.0 * std::f64::consts::PI / 180.0;

    /// A camera at `eye` looking at `target`, `y` up, with a 50° field of view, near 0.1 and far
    /// 10,000.
    #[must_use]
    pub const fn new(eye: Vec3, target: Vec3) -> Self {
        Self {
            eye,
            target,
            up: Vec3::Y,
            fov_y: Self::DEFAULT_FOV,
            near: 0.1,
            far: 10_000.0,
        }
    }

    /// Return this camera with `up` as its up direction.
    #[must_use]
    pub const fn up(mut self, up: Vec3) -> Self {
        self.up = up;
        self
    }

    /// Return this camera with a vertical field of view of `radians`.
    #[must_use]
    pub const fn fov(mut self, radians: f64) -> Self {
        self.fov_y = radians;
        self
    }

    /// Return this camera with `near` and `far` distances.
    #[must_use]
    pub const fn clip(mut self, near: f64, far: f64) -> Self {
        self.near = near;
        self.far = far;
        self
    }

    /// This camera with its field of view, near and far distances inside their limits (a
    /// non-finite value takes the default).
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let fov = if self.fov_y.is_finite() {
            self.fov_y.clamp(MIN_FOV, MAX_FOV)
        } else {
            Self::DEFAULT_FOV
        };
        let near = if self.near.is_finite() {
            self.near.max(MIN_NEAR)
        } else {
            0.1
        };
        let far = if self.far.is_finite() && self.far > near {
            self.far
        } else {
            near * 1.0e6
        };
        Self {
            fov_y: fov,
            near,
            far,
            ..*self
        }
    }

    /// The camera's orthonormal basis, or `None` when it has none (an eye on its target, or a
    /// non-finite position). An up direction parallel to the view falls back to the next world
    /// axis (`y`, then `z`, then `x`) that is not.
    #[must_use]
    pub fn basis(&self) -> Option<Basis> {
        if !self.eye.is_finite() || !self.target.is_finite() {
            return None;
        }
        let forward = (self.target - self.eye).normalized()?;
        let right = [self.up, Vec3::Y, Vec3::Z, Vec3::X]
            .into_iter()
            .filter(|up| up.is_finite())
            .find_map(|up| {
                let right = forward.cross(up);
                // Within 1e-9 of parallel (relative to the up vector's length) counts as parallel.
                (right.length() > 1.0e-9 * up.length().max(1.0e-300))
                    .then(|| right.normalized())
                    .flatten()
            })?;
        let up = right.cross(forward);
        Some(Basis { right, up, forward })
    }
}

impl Default for Camera {
    fn default() -> Self {
        Self::new(Vec3::new(0.0, 0.0, 10.0), Vec3::ZERO)
    }
}

/// A camera's orthonormal basis: screen right, screen up and the view direction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Basis {
    /// Screen right.
    pub right: Vec3,
    /// Screen up.
    pub up: Vec3,
    /// The view direction (into the screen).
    pub forward: Vec3,
}

/// A camera mapped to a viewport of terminal cells: what turns world points into viewport
/// cells.
///
/// The principal point is the viewport's whole-cell centre (`floor(width / 2)`,
/// `floor(height / 2)`); a world unit at depth `z` spans `fy / z` rows, with
/// `fy = (height / 2) / tan(fov / 2)`, and `fx = fy · cell_aspect` columns, so squares look
/// square on cells `cell_aspect` times as tall as they are wide.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lens {
    /// The sanitized camera.
    pub camera: Camera,
    /// Its basis.
    pub basis: Basis,
    /// Columns per world unit at depth 1.
    pub fx: f64,
    /// Rows per world unit at depth 1.
    pub fy: f64,
    /// The principal point's column (viewport-local).
    pub cx: f64,
    /// The principal point's row (viewport-local).
    pub cy: f64,
}

impl Lens {
    /// The lens of `camera` over a viewport of `size` cells, each `cell_aspect` times as tall as
    /// it is wide, or `None` when the camera has no basis, the viewport is empty or the aspect is
    /// not finite and positive.
    #[must_use]
    pub fn new(camera: &Camera, size: Size, cell_aspect: f64) -> Option<Self> {
        if size.width == 0 || size.height == 0 || !(cell_aspect.is_finite() && cell_aspect > 0.0) {
            return None;
        }
        let camera = camera.sanitized();
        let basis = camera.basis()?;
        let fy = f64::from(size.height) / 2.0 / libm::tan(camera.fov_y / 2.0);
        Some(Self {
            camera,
            basis,
            fx: fy * cell_aspect,
            fy,
            cx: f64::from(size.width / 2),
            cy: f64::from(size.height / 2),
        })
    }

    /// The depth of `point` along the view direction.
    #[must_use]
    pub fn depth(&self, point: Vec3) -> f64 {
        self.basis.forward.dot(point - self.camera.eye)
    }

    /// The viewport point `point` projects to, or `None` when it is nearer than the near
    /// distance.
    #[must_use]
    pub fn project(&self, point: Vec3) -> Option<[f64; 2]> {
        let d = point - self.camera.eye;
        let z = self.basis.forward.dot(d);
        if z.is_nan() || z < self.camera.near {
            return None;
        }
        let x = self.fx.mul_add(self.basis.right.dot(d) / z, self.cx);
        let y = (-self.fy).mul_add(self.basis.up.dot(d) / z, self.cy);
        (x.is_finite() && y.is_finite()).then_some([x, y])
    }
}
