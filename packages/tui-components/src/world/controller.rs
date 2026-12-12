//! Camera controls: a caller-owned orbit camera and a controller turning keys and the mouse
//! into its motion.

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect};

use super::camera::{Camera, Lens, MAX_FOV, MIN_FOV};
use super::scene::World;
use super::space::{Vec3, direction};
use super::surface::SurfaceId;

/// The steepest pitch an orbit keeps (just short of the poles, where the view would flip).
pub const MAX_PITCH: f64 = 89.0 * std::f64::consts::PI / 180.0;

/// A camera orbiting a target: caller-owned state (serializable, like the plane's camera).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct OrbitCamera {
    /// The point looked at and orbited.
    pub target: Vec3,
    /// The angle about `y` of the eye from the target, from `+z` toward `+x` (radians).
    pub yaw: f64,
    /// The angle of the eye above the target's horizontal plane (radians).
    pub pitch: f64,
    /// The eye's distance from the target.
    pub distance: f64,
    /// The vertical field of view (radians).
    pub fov_y: f64,
}

impl OrbitCamera {
    /// Ten units in front of the origin (`+z`), level, with the default field of view.
    pub const DEFAULT: Self = Self {
        target: Vec3::ZERO,
        yaw: 0.0,
        pitch: 0.0,
        distance: 10.0,
        fov_y: Camera::DEFAULT_FOV,
    };

    /// The camera: the eye at `distance` from the target in the orbit's direction, near and far
    /// planes at a thousandth and a thousand times the distance.
    #[must_use]
    pub fn camera(&self) -> Camera {
        let eye = self
            .target
            .add_scaled(direction(self.yaw, self.pitch), self.distance);
        let near = (self.distance * 1.0e-3).max(super::camera::MIN_NEAR);
        Camera::new(eye, self.target)
            .fov(self.fov_y)
            .clip(near, self.distance.max(1.0) * 1.0e3)
    }

    /// Orbit by `yaw` and `pitch` radians (the pitch stays within [`MAX_PITCH`]).
    pub fn orbit(&mut self, yaw: f64, pitch: f64) {
        self.yaw = (self.yaw + yaw).rem_euclid(std::f64::consts::TAU);
        self.pitch = (self.pitch + pitch).clamp(-MAX_PITCH, MAX_PITCH);
    }

    /// Move the target (and the eye with it) by `right` and `up` fractions of the distance,
    /// in the view plane.
    pub fn pan(&mut self, right: f64, up: f64) {
        let Some(basis) = self.camera().basis() else {
            return;
        };
        self.target = self
            .target
            .add_scaled(basis.right, right * self.distance)
            .add_scaled(basis.up, up * self.distance);
    }

    /// Move the eye toward the target (`factor` below 1) or away (above 1), within
    /// `limits`.
    pub fn dolly(&mut self, factor: f64, limits: (f64, f64)) {
        if factor.is_finite() && factor > 0.0 {
            self.distance = (self.distance * factor).clamp(limits.0, limits.1);
        }
    }

    /// Widen (`factor` above 1) or narrow the field of view, within 1° and 170°.
    pub fn zoom_fov(&mut self, factor: f64) {
        if factor.is_finite() && factor > 0.0 {
            self.fov_y = (self.fov_y * factor).clamp(MIN_FOV, MAX_FOV);
        }
    }

    /// Aim at the centre of every surface of `world` from the current direction, at the
    /// nearest distance where every surface's corners project inside `viewport`: the smart
    /// default view. (A bisection between the eye on the target and the distance that fits
    /// the surfaces' bounding sphere, 48 steps: the same answer on every system.)
    pub fn fit(&mut self, world: &World<'_>, viewport: Rect) {
        let points: Vec<Vec3> = world
            .surfaces()
            .iter()
            .flat_map(|surface| {
                let size = surface.size();
                let (w, h) = (f64::from(size.width), f64::from(size.height));
                let placement = *surface.placement();
                [[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]]
                    .map(|[u, v]| placement.point(size, world.aspect(), u, v))
            })
            .collect();
        let Some((center, radius)) = bounding_sphere(points.iter().copied()) else {
            return;
        };
        self.target = center;
        let sphere = fit_distance(radius, self.fov_y, viewport, world.aspect());
        let (width, height) = (f64::from(viewport.width), f64::from(viewport.height));
        let fits = |distance: f64| {
            let camera = Self { distance, ..*self }.camera();
            Lens::new(&camera, viewport.size(), world.aspect()).is_some_and(|lens| {
                points.iter().all(|point| {
                    lens.project(*point).is_some_and(|[x, y]| {
                        (0.0..=width).contains(&x) && (0.0..=height).contains(&y)
                    })
                })
            })
        };
        if !fits(sphere) {
            self.distance = sphere;
            return;
        }
        let (mut near, mut far) = (0.0, sphere);
        for _ in 0..48 {
            let middle = f64::midpoint(near, far);
            if fits(middle) {
                far = middle;
            } else {
                near = middle;
            }
        }
        self.distance = far;
    }

    /// Face surface `id` head-on from in front, its upper-left middle cell at the centre of
    /// `viewport`, at the distance where it is drawn cell for cell (so it is drawn exactly)
    /// when it fits, else where it just fits. Returns whether the surface exists.
    pub fn face(&mut self, world: &World<'_>, id: SurfaceId, viewport: Rect) -> bool {
        let Some(surface) = world.surface(id) else {
            return false;
        };
        let placement = surface.placement();
        let size = surface.size();
        let normal = placement.normal();
        self.yaw = libm::atan2(normal.x, normal.z).rem_euclid(std::f64::consts::TAU);
        self.pitch = libm::asin(normal.y.clamp(-1.0, 1.0)).clamp(-MAX_PITCH, MAX_PITCH);
        self.target = placement.point(
            size,
            world.aspect(),
            f64::from(size.width / 2),
            f64::from(size.height / 2),
        );
        // At scale 1 a column spans one column: fx · column / z = 1, with the field of view
        // the camera draws with (clamped as `camera()` clamps it).
        let fov = self.camera().sanitized().fov_y;
        let fy = f64::from(viewport.height) / 2.0 / libm::tan(fov / 2.0);
        let exact = fy * world.aspect() * placement.column;
        let fits = size.width <= viewport.width && size.height <= viewport.height;
        let distance = if fits {
            exact
        } else {
            let (w, h) = (f64::from(size.width), f64::from(size.height));
            let scale = (f64::from(viewport.width) / w).min(f64::from(viewport.height) / h);
            exact / scale
        };
        // An empty viewport or an invalid cell aspect has no such distance: keep the current one.
        if distance.is_finite() && distance > 0.0 {
            self.distance = distance;
        }
        true
    }
}

impl Default for OrbitCamera {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The centre and radius of a sphere around `points` (their bounding box's), or `None` for no
/// finite point.
fn bounding_sphere(points: impl Iterator<Item = Vec3>) -> Option<(Vec3, f64)> {
    let mut bounds: Option<(Vec3, Vec3)> = None;
    for p in points.filter(|p| p.is_finite()) {
        bounds = Some(bounds.map_or((p, p), |(lo, hi)| {
            (
                Vec3::new(lo.x.min(p.x), lo.y.min(p.y), lo.z.min(p.z)),
                Vec3::new(hi.x.max(p.x), hi.y.max(p.y), hi.z.max(p.z)),
            )
        }));
    }
    let (lo, hi) = bounds?;
    let center = lo.lerp(hi, 0.5);
    Some((center, (hi - center).length().max(1.0e-6)))
}

/// The distance at which a sphere of `radius` fits a viewport with field of view `fov_y`.
fn fit_distance(radius: f64, fov_y: f64, viewport: Rect, aspect: f64) -> f64 {
    let fov = if fov_y.is_finite() {
        fov_y.clamp(MIN_FOV, MAX_FOV)
    } else {
        Camera::DEFAULT_FOV
    };
    let tan_y = libm::tan(fov / 2.0);
    let height = f64::from(viewport.height.max(1));
    let width = f64::from(viewport.width.max(1));
    // The horizontal half-angle's tangent: the viewport's width in rows' units.
    let tan_x = tan_y * width / (height * aspect);
    let tan = tan_y.min(tan_x);
    radius / libm::sin(libm::atan(tan))
}

/// How the [`CameraController`] moves the camera.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CameraControls {
    /// Radians of orbit per column dragged (rows count twice, as they are twice as tall).
    pub orbit_per_cell: f64,
    /// Radians of orbit per key press.
    pub orbit_step: f64,
    /// Fraction of the distance panned per key press.
    pub pan_step: f64,
    /// Distance factor per wheel notch or key press toward the target.
    pub dolly_step: f64,
    /// Smallest and largest distance.
    pub distance: (f64, f64),
    /// Field of view factor per key press.
    pub fov_step: f64,
}

impl CameraControls {
    /// Half a degree per column dragged, 10° per key, 5% of the distance per pan key, 15% per
    /// dolly step between 0.05 and 100,000 units, 10% field of view per key.
    pub const DEFAULT: Self = Self {
        orbit_per_cell: 0.5 * std::f64::consts::PI / 180.0,
        orbit_step: 10.0 * std::f64::consts::PI / 180.0,
        pan_step: 0.05,
        dolly_step: 0.85,
        distance: (0.05, 1.0e5),
        fov_step: 1.1,
    };
}

impl Default for CameraControls {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A drag in progress.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Drag {
    last: Point,
    pan: bool,
}

/// Caller-owned pointer and keyboard camera control (see [`OrbitCamera`]):
///
/// | Input | Motion |
/// | --- | --- |
/// | Left drag | orbit |
/// | Right or middle drag, shift + left drag | pan in the view plane |
/// | Wheel | dolly toward (up) or away from (down) the target |
/// | Arrows | orbit ([`Self::key`]) |
/// | Shift + arrows | pan |
/// | `+` / `-` | dolly |
/// | `[` / `]` | narrow or widen the field of view |
///
/// Route events through [`super::WorldInput`] first: a drag that started on a surface whose
/// component took the press belongs to that surface.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CameraController {
    /// How the camera moves.
    pub controls: CameraControls,
    drag: Option<Drag>,
}

impl CameraController {
    /// A controller with `controls`.
    #[must_use]
    pub const fn new(controls: CameraControls) -> Self {
        Self {
            controls,
            drag: None,
        }
    }

    /// Whether a drag is in progress.
    #[must_use]
    pub const fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Move `camera` for `mouse`; returns whether it moved (or a drag started or ended).
    pub fn mouse(&mut self, mouse: MouseEvent, camera: &mut OrbitCamera) -> bool {
        let controls = self.controls;
        match mouse.kind {
            MouseEventKind::Down(button) => {
                let pan = button != MouseButton::Left || mouse.modifiers.shift;
                self.drag = Some(Drag {
                    last: mouse.position,
                    pan,
                });
                false
            }
            MouseEventKind::Drag(_) => {
                let Some(drag) = self.drag.as_mut() else {
                    return false;
                };
                let dx = f64::from(mouse.position.x) - f64::from(drag.last.x);
                let dy = f64::from(mouse.position.y) - f64::from(drag.last.y);
                drag.last = mouse.position;
                if dx == 0.0 && dy == 0.0 {
                    return false;
                }
                if drag.pan {
                    // A column is about a hundredth of the view at the default distance.
                    let per_cell = controls.pan_step / 5.0;
                    camera.pan(-dx * per_cell, dy * 2.0 * per_cell);
                } else {
                    camera.orbit(
                        -dx * controls.orbit_per_cell,
                        dy * 2.0 * controls.orbit_per_cell,
                    );
                }
                true
            }
            MouseEventKind::Up(_) => self.drag.take().is_some(),
            MouseEventKind::ScrollUp => {
                camera.dolly(controls.dolly_step, controls.distance);
                true
            }
            MouseEventKind::ScrollDown => {
                camera.dolly(1.0 / controls.dolly_step, controls.distance);
                true
            }
            _ => false,
        }
    }

    /// Move `camera` for the default key bindings (see the [type docs](Self)); returns whether
    /// the key is one of them.
    pub fn key(&self, stroke: KeyStroke, camera: &mut OrbitCamera) -> bool {
        let c = self.controls;
        let shift = stroke.modifiers.shift;
        match stroke.key {
            KeyCode::Left if shift => camera.pan(-c.pan_step, 0.0),
            KeyCode::Right if shift => camera.pan(c.pan_step, 0.0),
            KeyCode::Up if shift => camera.pan(0.0, c.pan_step),
            KeyCode::Down if shift => camera.pan(0.0, -c.pan_step),
            KeyCode::Left => camera.orbit(c.orbit_step, 0.0),
            KeyCode::Right => camera.orbit(-c.orbit_step, 0.0),
            KeyCode::Up => camera.orbit(0.0, c.orbit_step),
            KeyCode::Down => camera.orbit(0.0, -c.orbit_step),
            KeyCode::Char('+' | '=') => camera.dolly(c.dolly_step, c.distance),
            KeyCode::Char('-' | '_') => camera.dolly(1.0 / c.dolly_step, c.distance),
            KeyCode::Char('[') => camera.zoom_fov(1.0 / c.fov_step),
            KeyCode::Char(']') => camera.zoom_fov(c.fov_step),
            _ => return false,
        }
        true
    }
}
