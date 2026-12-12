//! How a camera sees one surface: its projection to the viewport, its depths, and the cells it
//! may be drawn in.

use bmux_tui::geometry::{Rect, Size};
use bmux_tui::projection::{Projection, ProjectionError};
use bmux_tui::resample::PictureMapping;

use super::camera::Lens;
use super::surface::Placement;

/// Snapping tolerance: matrix entries within this (relative) distance of an exact form are
/// snapped to it, so a surface facing the camera head-on takes the exact paths.
const SNAP: f64 = 1.0e-9;

/// Why a surface is not drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Culled {
    /// The camera has no basis (an eye on its target) or the viewport is empty.
    Camera,
    /// Every corner is nearer than the near distance (or behind the camera).
    Behind,
    /// Every corner is farther than the far distance.
    Beyond,
    /// The surface faces away from the camera and is one-sided.
    BackFace,
    /// The surface is seen side-on: it covers no area.
    Sideways,
    /// The surface is empty or lands on no cell of the viewport.
    Outside,
    /// Its projection was refused (a budget of [`bmux_tui::projection::ProjectionLimits`]).
    Refused(ProjectionError),
}

/// How a camera sees one surface: the projection from its local cells to viewport cells and
/// the depth of every local point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurfaceView {
    projection: Projection,
    /// The homogeneous map `[x·z, y·z, z]` of local `(u, v, 1)`, viewport-local, unnormalised.
    homogeneous: [f64; 9],
    size: Size,
    corner_depths: [f64; 4],
    center_depth: f64,
    front: bool,
    crosses: bool,
}

impl SurfaceView {
    /// The projection from the surface's local cells to viewport-local cells.
    #[must_use]
    pub const fn projection(&self) -> &Projection {
        &self.projection
    }

    /// The surface's size in cells.
    #[must_use]
    pub const fn size(&self) -> Size {
        self.size
    }

    /// The depth (along the view direction) of the local point `local`.
    #[must_use]
    pub const fn depth_at(&self, local: [f64; 2]) -> f64 {
        let m = &self.homogeneous;
        m[6].mul_add(local[0], m[7].mul_add(local[1], m[8]))
    }

    /// The depths of the corners: top-left, top-right, bottom-right, bottom-left.
    #[must_use]
    pub const fn corner_depths(&self) -> [f64; 4] {
        self.corner_depths
    }

    /// The depth of the surface's centre: its painter's order.
    #[must_use]
    pub const fn center_depth(&self) -> f64 {
        self.center_depth
    }

    /// Whether the camera sees the surface's front.
    #[must_use]
    pub const fn front_facing(&self) -> bool {
        self.front
    }

    /// Whether the surface crosses the near or far plane (it is drawn in row runs).
    #[must_use]
    pub const fn crosses_clip_planes(&self) -> bool {
        self.crosses
    }

    /// How large a local cell at the local point `local` is drawn, in viewport cells per local
    /// cell (the square root of the projection's Jacobian determinant there): 1 at the
    /// distance where the surface is drawn cell for cell, less farther away. `None` behind the
    /// camera.
    #[must_use]
    pub fn scale_at(&self, local: [f64; 2]) -> Option<f64> {
        let m = &self.homogeneous;
        let [column, row] = local;
        let depth = m[6].mul_add(column, m[7].mul_add(row, m[8]));
        if depth.is_nan() || depth <= 0.0 {
            return None;
        }
        let across = m[0].mul_add(column, m[1].mul_add(row, m[2])) / depth;
        let down = m[3].mul_add(column, m[4].mul_add(row, m[5])) / depth;
        let j00 = (-across).mul_add(m[6], m[0]) / depth;
        let j01 = (-across).mul_add(m[7], m[1]) / depth;
        let j10 = (-down).mul_add(m[6], m[3]) / depth;
        let j11 = (-down).mul_add(m[7], m[4]) / depth;
        let det = j00.mul_add(j11, -(j01 * j10));
        let scale = det.abs().sqrt();
        scale.is_finite().then_some(scale)
    }

    /// The smallest and largest [`Self::scale_at`] over the surface's corners that are in front
    /// of the camera (`(0, 0)` when none is).
    #[must_use]
    pub fn scale_range(&self) -> (f64, f64) {
        let (w, h) = (f64::from(self.size.width), f64::from(self.size.height));
        let mut range: Option<(f64, f64)> = None;
        for corner in [[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]] {
            if let Some(scale) = self.scale_at(corner) {
                range =
                    Some(range.map_or((scale, scale), |(lo, hi)| (lo.min(scale), hi.max(scale))));
            }
        }
        range.unwrap_or((0.0, 0.0))
    }

    /// The viewport cells (viewport-local rectangles, row runs of equal extent on consecutive
    /// rows merged) where the surface may be drawn inside `viewport` (`Size` of the viewport):
    /// all of it for a surface between the near and far planes, else exactly the cells whose
    /// centre samples a point of the surface's plane between them (the near plane cut at cell
    /// centres).
    #[must_use]
    pub fn clips(&self, viewport: Size, near: f64, far: f64) -> Vec<Rect> {
        let whole = Rect::new(0, 0, viewport.width, viewport.height);
        let bounds = Rect::new(0, 0, self.size.width, self.size.height);
        let mapping = PictureMapping::new(bounds, self.projection, [0, 0], whole);
        let visible = mapping.visible();
        if visible.is_empty() {
            return Vec::new();
        }
        if !self.crosses {
            return vec![visible];
        }
        let mut rects: Vec<Rect> = Vec::new();
        // Rectangles still growing downward, by their columns.
        let mut open: Vec<(u16, u16, usize)> = Vec::new();
        for y in visible.y..visible.bottom() {
            let mut runs: Vec<(u16, u16)> = Vec::new();
            let mut start: Option<u16> = None;
            for x in visible.x..=visible.right() {
                let inside = x < visible.right()
                    && mapping
                        .sample(i64::from(x), i64::from(y))
                        .is_some_and(|local| {
                            let depth = self.depth_at(local);
                            depth >= near && depth <= far
                        });
                match (inside, start) {
                    (true, None) => start = Some(x),
                    (false, Some(first)) => {
                        runs.push((first, x));
                        start = None;
                    }
                    _ => {}
                }
            }
            let mut still_open = Vec::with_capacity(runs.len());
            for (left, right) in runs {
                if let Some(&(_, _, index)) =
                    open.iter().find(|(l, r, _)| *l == left && *r == right)
                {
                    rects[index].height += 1;
                    still_open.push((left, right, index));
                } else {
                    rects.push(Rect::new(left, y, right - left, 1));
                    still_open.push((left, right, rects.len() - 1));
                }
            }
            open = still_open;
        }
        rects
    }
}

/// How `lens` sees a surface of `size` cells at `placement` on cells `cell_aspect` times as tall
/// as wide, or why it is not drawn.
pub fn view(
    lens: &Lens,
    placement: &Placement,
    size: Size,
    cell_aspect: f64,
    two_sided: bool,
) -> Result<SurfaceView, Culled> {
    if size.width == 0 || size.height == 0 {
        return Err(Culled::Outside);
    }
    let finite = placement.center.is_finite()
        && placement.right.is_finite()
        && placement.up.is_finite()
        && placement.column.is_finite()
        && placement.column > 0.0;
    if !finite {
        return Err(Culled::Refused(ProjectionError::NonFinite));
    }
    let eye = lens.camera.eye;
    let toward_eye = eye - placement.center;
    let facing = placement.normal().dot(toward_eye);
    if facing == 0.0 {
        return Err(Culled::Sideways);
    }
    let front = facing > 0.0;
    if !front && !two_sided {
        return Err(Culled::BackFace);
    }
    let (w, h) = (f64::from(size.width), f64::from(size.height));
    let (column, row) = placement.steps(cell_aspect);
    let origin = placement.point(size, cell_aspect, 0.0, 0.0) - eye;
    let basis = &lens.basis;
    // Camera-space coordinates of the local axes and origin.
    let axis = |direction: super::space::Vec3| {
        [
            direction.dot(column),
            direction.dot(row),
            direction.dot(origin),
        ]
    };
    let rx = axis(basis.right);
    let uy = axis(basis.up);
    let fz = axis(basis.forward);
    let mut m = [0.0; 9];
    for k in 0..3 {
        m[k] = lens.cx.mul_add(fz[k], lens.fx * rx[k]);
        m[3 + k] = lens.cy.mul_add(fz[k], -(lens.fy * uy[k]));
        m[6 + k] = fz[k];
    }
    let depth = |u: f64, v: f64| m[6].mul_add(u, m[7].mul_add(v, m[8]));
    let corner_depths = [depth(0.0, 0.0), depth(w, 0.0), depth(w, h), depth(0.0, h)];
    let center_depth = depth(w / 2.0, h / 2.0);
    let camera = &lens.camera;
    if corner_depths.iter().all(|z| *z < camera.near) {
        return Err(Culled::Behind);
    }
    if corner_depths.iter().all(|z| *z > camera.far) {
        return Err(Culled::Beyond);
    }
    let crosses = corner_depths
        .iter()
        .any(|z| *z < camera.near || *z > camera.far);
    let projection = projection(&m, corner_depths, size, center_depth).map_err(|error| {
        if error == ProjectionError::NotInvertible {
            Culled::Sideways
        } else {
            Culled::Refused(error)
        }
    })?;
    Ok(SurfaceView {
        projection,
        homogeneous: m,
        size,
        corner_depths,
        center_depth,
        front,
        crosses,
    })
}

/// The projection of the homogeneous map `m` of a surface of `size` with the given depths: an
/// affine map (snapped to its exact class) when the depth is constant across the surface,
/// else a homography normalised at the farthest corner.
fn projection(
    m: &[f64; 9],
    corner_depths: [f64; 4],
    size: Size,
    center_depth: f64,
) -> Result<Projection, ProjectionError> {
    let (w, h) = (f64::from(size.width), f64::from(size.height));
    let variation = m[6].abs().mul_add(w, m[7].abs() * h);
    if variation <= SNAP * center_depth.abs() && center_depth > 0.0 {
        // Constant depth: an affine map, divided by it.
        let z = m[8];
        let mut affine = [m[0] / z, m[1] / z, m[2] / z, m[3] / z, m[4] / z, m[5] / z];
        snap_affine(&mut affine, size);
        return Projection::from_affine(affine);
    }
    // The farthest corner, in whole cells, is the pivot: its depth is the largest, so the
    // normalised coefficients stay bounded however near the rest of the surface comes.
    let corners = [
        [0_u16, 0],
        [size.width, 0],
        [size.width, size.height],
        [0, size.height],
    ];
    let (far, _) = corner_depths.iter().enumerate().fold(
        (0, f64::NEG_INFINITY),
        |(best, depth), (index, z)| {
            if *z > depth {
                (index, *z)
            } else {
                (best, depth)
            }
        },
    );
    let [px, py] = corners[far].map(f64::from);
    let kernel = [
        m[0],
        m[1],
        m[0].mul_add(px, m[1].mul_add(py, m[2])),
        m[3],
        m[4],
        m[3].mul_add(px, m[4].mul_add(py, m[5])),
        m[6],
        m[7],
        m[6].mul_add(px, m[7].mul_add(py, m[8])),
    ];
    let kernel = Projection::from_matrix(kernel)?;
    Ok(kernel.child(-i64::from(corners[far][0]), -i64::from(corners[far][1])))
}

/// Snap an affine map `[a b c; d e f]` of a surface of `size` to the exact forms it is within
/// [`SNAP`] of: shears that move no corner by more than that to zero, equal scales to one, a
/// scale of one to exactly one, and whole translations to whole numbers.
// Exact comparisons: snapping produces exact values.
#[allow(clippy::float_cmp)]
fn snap_affine(m: &mut [f64; 6], size: Size) {
    let (w, h) = (f64::from(size.width), f64::from(size.height));
    let near = |a: f64, b: f64| (a - b).abs() <= SNAP * a.abs().max(b.abs()).max(1.0);
    if m[1].abs() * h <= SNAP {
        m[1] = 0.0;
    }
    if m[3].abs() * w <= SNAP {
        m[3] = 0.0;
    }
    if near(m[0], 1.0) {
        m[0] = 1.0;
    }
    if near(m[4], 1.0) {
        m[4] = 1.0;
    }
    if m[0] != m[4] && near(m[0], m[4]) {
        m[4] = m[0];
    }
    for k in [2, 5] {
        let whole = m[k].round();
        if near(m[k], whole) {
            m[k] = whole;
        }
    }
}
