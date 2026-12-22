//! A view as the GPU sees it: camera space, clip space and the depth that is stored.

use bmux_tui_components::raster3d::{Affine, View};
use bmux_tui_components::world::Vec3;

/// A vector in camera space: right, up, forward.
pub type Camera = [f64; 3];

/// How the depth a target stores becomes `1 / z`: `stored * scale + offset`. Nothing was drawn
/// where it stores `0`.
///
/// What is stored falls linearly with `1 / z` from the near plane to `0` at the far one, so it
/// is exact where it matters, and a greater one is nearer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DepthScale {
    /// The factor.
    pub scale: f64,
    /// What is added after.
    pub offset: f64,
}

impl DepthScale {
    /// `1 / z` for a stored depth, `0` where nothing was drawn.
    #[must_use]
    pub fn inverse(self, stored: f32) -> f64 {
        if stored > 0.0 {
            f64::from(stored).mul_add(self.scale, self.offset)
        } else {
            0.0
        }
    }
}

impl Default for DepthScale {
    fn default() -> Self {
        Self {
            scale: 1.0,
            offset: 0.0,
        }
    }
}

/// A view's lens, in the terms the shaders use.
#[derive(Debug, Clone, Copy)]
pub struct Projection<'v> {
    pub view: &'v View,
    /// `1 / far`, and one over how much `1 / z` changes from the far plane to the near one.
    inverse_far: f64,
    span: f64,
    /// How far above its near plane a biased quad's depth reaches: every stored depth is
    /// divided by it. `1` where none does.
    pub headroom: f64,
}

impl<'v> Projection<'v> {
    pub fn new(view: &'v View) -> Self {
        let camera = view.camera();
        let inverse_far = 1.0 / camera.far;
        Self {
            view,
            inverse_far,
            span: 1.0 / (1.0 / camera.near - inverse_far),
            headroom: 1.0,
        }
    }

    pub fn depth_scale(&self) -> DepthScale {
        DepthScale {
            scale: self.headroom / self.span,
            offset: self.inverse_far,
        }
    }

    /// The stored depth of `inverse`, `1 / z`, before the headroom.
    pub fn stored(&self, inverse: f64) -> f64 {
        (inverse - self.inverse_far) * self.span
    }

    /// Clip space `x` and `y` from camera space: see the shaders' `View`.
    pub fn scale(&self) -> [f64; 4] {
        let lens = self.view.lens();
        let size = self.view.pixels();
        let (width, height) = (f64::from(size.width), f64::from(size.height));
        [
            2.0 * lens.fx / width,
            2.0 * lens.cx / width - 1.0,
            2.0 * lens.fy / height,
            1.0 - 2.0 * lens.cy / height,
        ]
    }

    /// Clip space `z` is the first less the depth times the second.
    pub fn near(&self) -> [f64; 2] {
        [self.span, self.span * self.inverse_far]
    }

    /// Where `point` is on the view, in pixels.
    pub fn pixel(&self, [right, up, depth]: Camera) -> [f64; 2] {
        let lens = self.view.lens();
        let inverse = 1.0 / depth;
        [
            (lens.fx * right).mul_add(inverse, lens.cx),
            (-lens.fy * up).mul_add(inverse, lens.cy),
        ]
    }

    /// The world direction `v` in camera space.
    pub const fn turn(&self, v: Vec3) -> Camera {
        let basis = &self.view.lens().basis;
        [basis.right.dot(v), basis.up.dot(v), basis.forward.dot(v)]
    }

    /// The matrix by rows that carries `affine`'s space to camera space, its origin moved to
    /// `origin`.
    pub fn local(&self, affine: &Affine, origin: Vec3) -> [[f64; 4]; 3] {
        let to = self.view.to_camera(affine.apply(origin));
        let rows = self.rows(&affine.matrix);
        std::array::from_fn(|row| [rows[row][0], rows[row][1], rows[row][2], to[row]])
    }

    /// The camera's basis times `matrix`, by rows.
    pub fn rows(&self, matrix: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
        let columns: [Camera; 3] = std::array::from_fn(|column| {
            self.turn(Vec3::new(
                matrix[0][column],
                matrix[1][column],
                matrix[2][column],
            ))
        });
        std::array::from_fn(|row| std::array::from_fn(|column| columns[column][row]))
    }
}
