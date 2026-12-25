//! The view (a camera over a pixel grid, and its frustum) and the environment (sky, light,
//! fog).

use bmux_color::Rgb;
use bmux_tui::geometry::Size;

use crate::world::{Camera, Lens, Vec3};

/// How far beyond the viewport, in pixels, triangles are clipped: projected coordinates stay
/// within this band around the buffer.
pub const GUARD_BAND: f64 = 2.0;

/// A clip plane in camera space: inside where `a·x + b·y + c·z + d ≥ 0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Plane {
    pub(super) a: f64,
    pub(super) b: f64,
    pub(super) c: f64,
    pub(super) d: f64,
}

impl Plane {
    #[allow(clippy::inline_always)] // Compiled for the kernels that call it: see `dispatch!`.
    #[inline(always)]
    pub(super) const fn distance(&self, p: [f64; 3]) -> f64 {
        self.a
            .mul_add(p[0], self.b.mul_add(p[1], self.c.mul_add(p[2], self.d)))
    }

    /// This plane scaled so its normal has unit length (distances in world units).
    fn normalized(self) -> Self {
        let length = Vec3::new(self.a, self.b, self.c).length();
        if length.is_finite() && length > 0.0 {
            Self {
                a: self.a / length,
                b: self.b / length,
                c: self.c / length,
                d: self.d / length,
            }
        } else {
            self
        }
    }
}

/// A camera over a buffer of pixels, two per cell: the lens that projects camera space to
/// pixels and the planes of the frustum.
///
/// The lens is [`crate::world::Lens`] over the pixel grid (`width × 2 · rows` pixels, each
/// `cell_aspect / 2` times as tall as wide): the world's field-of-view and principal-point
/// conventions at twice the vertical resolution, with the principal point on the pixel row
/// of the world's (`2 · floor(rows / 2)`), so pixel row `2 · r` begins where the world draws
/// cell row `r`. Camera space is `x` right, `y` up and `z` along the view direction; pixel
/// `(px, py)` is sampled at its centre `(px + 0.5, py + 0.5)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    lens: Lens,
    cells: Size,
    width: u16,
    height: u16,
    planes: [Plane; 6],
    unit_planes: [Plane; 6],
    /// Samples per pixel, across and down: more than one only from [`Self::sampled`].
    samples: [u16; 2],
}

impl View {
    /// The view of `camera` over a viewport of `cells`, each `cell_aspect` times as tall as it
    /// is wide; `None` when the camera has no basis (see [`Camera::basis`]), the viewport is
    /// empty or taller than 32,767 rows, or the aspect is not finite and positive.
    #[must_use]
    pub fn new(camera: &Camera, cells: Size, cell_aspect: f64) -> Option<Self> {
        Self::with_density(camera, cells, cell_aspect, [1, 2])
    }

    /// The view of `camera` over a viewport of `cells` drawn at `density` pixels per cell
    /// (columns, rows), for a presenter that shows the buffer as an image at that resolution
    /// rather than as half-block cells ([`super::FrameBuffer::image_payload`]). [`Self::new`]
    /// is `[1, 2]`. The lens covers the same part of the scene at any density: the principal
    /// point sits on the corner of cell `(floor(columns / 2), floor(rows / 2))`, as in the
    /// world, and pixel `(px, py)` is sampled at cell position `((px + 0.5) / dx, (py + 0.5) /
    /// dy)`. `None` as for [`Self::new`], and when either density is zero or the buffer would
    /// be wider than 65,535 or taller than 65,534 pixels.
    #[must_use]
    pub fn with_density(
        camera: &Camera,
        cells: Size,
        cell_aspect: f64,
        density: [u16; 2],
    ) -> Option<Self> {
        let [dx, dy] = density;
        if dx == 0 || dy == 0 {
            return None;
        }
        let width = cells.width.checked_mul(dx)?;
        let height = cells.height.checked_mul(dy).filter(|&h| h < u16::MAX)?;
        let aspect = cell_aspect * f64::from(dx) / f64::from(dy);
        let mut lens = Lens::new(camera, Size::new(width, height), aspect)?;
        // The world's lens puts the principal point on the whole cell row `floor(rows / 2)` and
        // column `floor(columns / 2)`: the pixel row and column where that cell begins (with
        // two pixels per cell and an odd number of rows, one pixel above the buffer's middle),
        // so a world surface's cells land on exactly the pixels under them.
        lens.cx = f64::from(cells.width / 2) * f64::from(dx);
        lens.cy = f64::from(cells.height / 2) * f64::from(dy);
        Some(Self::framed(lens, cells, width, height, [1, 1]))
    }

    /// This view with `samples` samples to a pixel, across and down: what is a pixel to the
    /// methods of the result is a sample. `None` when that is more across or down than a buffer
    /// may have.
    ///
    /// Scaling by a power of two is exact, so a scene's vertices lie where they do in a view of
    /// that many times the density.
    pub(super) fn sampled(&self, samples: [u16; 2]) -> Option<Self> {
        if samples == [1, 1] {
            return Some(*self);
        }
        let width = self.width.checked_mul(samples[0])?;
        let height = self.height.checked_mul(samples[1])?;
        if height == u16::MAX {
            return None;
        }
        let [across, down] = samples.map(f64::from);
        let mut lens = self.lens;
        lens.fx *= across;
        lens.cx *= across;
        lens.fy *= down;
        lens.cy *= down;
        Some(Self::framed(lens, self.cells, width, height, samples))
    }

    /// Samples per pixel, across and down.
    pub(super) const fn samples(&self) -> [u16; 2] {
        self.samples
    }

    /// The view through `lens`, its frustum worked out.
    fn framed(lens: Lens, cells: Size, width: u16, height: u16, samples: [u16; 2]) -> Self {
        let (w, h) = (f64::from(width), f64::from(height));
        let (fx, fy, cx, cy) = (lens.fx, lens.fy, lens.cx, lens.cy);
        let near = lens.camera.near;
        let far = lens.camera.far;
        let planes = [
            Plane {
                a: 0.0,
                b: 0.0,
                c: 1.0,
                d: -near,
            },
            Plane {
                a: 0.0,
                b: 0.0,
                c: -1.0,
                d: far,
            },
            Plane {
                a: fx,
                b: 0.0,
                c: cx + GUARD_BAND,
                d: 0.0,
            },
            Plane {
                a: -fx,
                b: 0.0,
                c: w + GUARD_BAND - cx,
                d: 0.0,
            },
            Plane {
                a: 0.0,
                b: -fy,
                c: cy + GUARD_BAND,
                d: 0.0,
            },
            Plane {
                a: 0.0,
                b: fy,
                c: h + GUARD_BAND - cy,
                d: 0.0,
            },
        ];
        Self {
            lens,
            cells,
            width,
            height,
            planes,
            unit_planes: planes.map(Plane::normalized),
            samples,
        }
    }

    /// The pixel lens.
    #[must_use]
    pub const fn lens(&self) -> &Lens {
        &self.lens
    }

    /// The viewport in cells.
    #[must_use]
    pub const fn cells(&self) -> Size {
        self.cells
    }

    /// The buffer's size in pixels: the viewport's size times the density (for [`Self::new`],
    /// its width and twice its height).
    #[must_use]
    pub const fn pixels(&self) -> Size {
        Size::new(self.width, self.height)
    }

    /// The sanitized camera.
    #[must_use]
    pub const fn camera(&self) -> &Camera {
        &self.lens.camera
    }

    pub(super) const fn planes(&self) -> &[Plane; 6] {
        &self.planes
    }

    /// `point` in camera space: `[right, up, depth]` from the eye.
    #[must_use]
    #[allow(clippy::inline_always)] // Compiled for the kernels that call it: see `dispatch!`.
    #[inline(always)]
    pub const fn to_camera(&self, point: Vec3) -> [f64; 3] {
        let d = Vec3::new(
            point.x - self.lens.camera.eye.x,
            point.y - self.lens.camera.eye.y,
            point.z - self.lens.camera.eye.z,
        );
        [
            self.lens.basis.right.dot(d),
            self.lens.basis.up.dot(d),
            self.lens.basis.forward.dot(d),
        ]
    }

    /// The pixel position `point` projects to, or `None` when it is nearer than the near plane.
    #[must_use]
    pub fn project(&self, point: Vec3) -> Option<[f64; 2]> {
        let [x, y, z] = self.to_camera(point);
        if z.is_nan() || z < self.lens.camera.near {
            return None;
        }
        let px = self.lens.fx.mul_add(x / z, self.lens.cx);
        let py = (-self.lens.fy).mul_add(y / z, self.lens.cy);
        (px.is_finite() && py.is_finite()).then_some([px, py])
    }

    /// Whether a sphere may show: false only when it lies wholly outside one frustum plane (or
    /// is not finite).
    #[must_use]
    pub fn sphere_visible(&self, center: Vec3, radius: f64) -> bool {
        self.sphere_test(center, radius) != Containment::Outside
    }

    /// Where a sphere lies relative to the frustum.
    pub(super) fn sphere_test(&self, center: Vec3, radius: f64) -> Containment {
        if !(center.is_finite() && radius.is_finite()) {
            return Containment::Outside;
        }
        let p = self.to_camera(center);
        let mut inside = true;
        for plane in &self.unit_planes {
            let distance = plane.distance(p);
            if distance < -radius {
                return Containment::Outside;
            }
            if distance < radius {
                inside = false;
            }
        }
        if inside {
            Containment::Inside
        } else {
            Containment::Crossing
        }
    }

    /// Whether an axis-aligned box may show: false only when its eight corners lie outside one
    /// frustum plane (or it is not finite).
    #[must_use]
    pub fn box_visible(&self, min: Vec3, max: Vec3) -> bool {
        if !(min.is_finite() && max.is_finite()) {
            return false;
        }
        let corners: [[f64; 3]; 8] = std::array::from_fn(|index| {
            self.to_camera(Vec3::new(
                if index & 1 == 0 { min.x } else { max.x },
                if index & 2 == 0 { min.y } else { max.y },
                if index & 4 == 0 { min.z } else { max.z },
            ))
        });
        self.planes
            .iter()
            .all(|plane| corners.iter().any(|&corner| plane.distance(corner) >= 0.0))
    }

    /// The points `(x, z)` bounding the frustum's footprint on the ground out to `depth`: the
    /// eye and the four corners of the viewport at that depth.
    pub(super) fn footprint(&self, depth: f64) -> [[f64; 2]; 5] {
        let lens = &self.lens;
        let basis = &lens.basis;
        let eye = lens.camera.eye;
        let (w, h) = (f64::from(self.width), f64::from(self.height));
        let left = -(lens.cx + GUARD_BAND) / lens.fx;
        let right = (w + GUARD_BAND - lens.cx) / lens.fx;
        let top = (lens.cy + GUARD_BAND) / lens.fy;
        let bottom = -(h + GUARD_BAND - lens.cy) / lens.fy;
        let corner = |sx: f64, sy: f64| {
            let point = eye
                .add_scaled(basis.forward, depth)
                .add_scaled(basis.right, sx * depth)
                .add_scaled(basis.up, sy * depth);
            [point.x, point.z]
        };
        [
            [eye.x, eye.z],
            corner(left, top),
            corner(right, top),
            corner(left, bottom),
            corner(right, bottom),
        ]
    }
}

/// Where bounds lie relative to the frustum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Containment {
    Outside,
    Crossing,
    Inside,
}

/// A directional light.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DirectionalLight {
    /// The direction the light travels (from the light toward the scene).
    pub direction: Vec3,
    /// Its colour.
    pub color: Rgb,
}

/// Distance fog toward the sky colour, by view depth.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Fog {
    /// No fog.
    #[default]
    None,
    /// None nearer than `start`, rising linearly to all sky at `end`.
    Linear {
        /// Where fog begins.
        start: f64,
        /// Where everything is sky.
        end: f64,
    },
    /// A fraction `1 − exp(−density · depth)` of sky.
    Exponential {
        /// How thick the fog is, per world unit.
        density: f64,
    },
}

impl Fog {
    /// How much of the sky shows at view depth `depth`, in `[0, 1]`.
    #[must_use]
    pub fn amount(&self, depth: f64) -> f64 {
        let amount = match *self {
            Self::None => 0.0,
            Self::Linear { start, end } => {
                if !(start.is_finite() && end.is_finite()) {
                    0.0
                } else if end > start {
                    (depth - start) / (end - start)
                } else if depth >= start {
                    1.0
                } else {
                    0.0
                }
            }
            Self::Exponential { density } => {
                if density.is_finite() && density > 0.0 {
                    1.0 - libm::exp(-density * depth)
                } else {
                    0.0
                }
            }
        };
        if amount.is_nan() {
            0.0
        } else {
            amount.clamp(0.0, 1.0)
        }
    }
}

/// What lights a scene and what lies behind it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Environment {
    /// The colour of every pixel nothing covers, and of the fog.
    pub sky: Rgb,
    /// The light.
    pub light: DirectionalLight,
    /// The light every surface receives whatever its direction, in `[0, 1]`.
    pub ambient: f64,
    /// Distance fog.
    pub fog: Fog,
}

impl Environment {
    /// A pale sky, white light from above and slightly behind the default camera, an ambient
    /// level of 0.35 and no fog.
    pub const DEFAULT: Self = Self {
        sky: Rgb::new(150, 185, 220),
        light: DirectionalLight {
            direction: Vec3::new(-0.4, -1.0, -0.3),
            color: Rgb::WHITE,
        },
        ambient: 0.35,
        fog: Fog::None,
    };
}

impl Default for Environment {
    fn default() -> Self {
        Self::DEFAULT
    }
}
