//! The cameras: a spring-damped chase camera with a field of view that widens with speed, a
//! hood camera, and a free orbit camera (`world::OrbitCamera` moved by `world::CameraController`).
//!
//! The chase camera's spring advances with the simulation's fixed steps, so it is as
//! deterministic as the game; a frame between two steps interpolates its eye.

use bmux_tui::event::MouseEvent;
use bmux_tui_components::world::{Camera, CameraController, CameraControls, OrbitCamera, Vec3};

use crate::game::car::Car;
use crate::game::math::{Vec2, wrap_angle};

/// Nothing nearer is drawn (m).
pub const NEAR: f64 = 0.25;
/// Nothing farther is drawn (m): the fog has turned everything into sky by then.
pub const FAR: f64 = 260.0;
/// The chase camera's field of view at a standstill (rad).
pub const CHASE_FOV: f64 = 58.0 * std::f64::consts::PI / 180.0;
/// How much wider it gets at top speed (rad).
const CHASE_FOV_GAIN: f64 = 22.0 * std::f64::consts::PI / 180.0;
/// The speed at which the field of view is widest (m/s).
const FOV_SPEED: f64 = 46.0;
/// The spring's stiffness (1/s²); critically damped.
const STIFFNESS: f64 = 38.0;

/// Which camera draws the scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraMode {
    /// Behind the car, on a spring.
    Chase,
    /// On the bonnet.
    Hood,
    /// Around the car, moved by the mouse.
    Orbit,
}

impl CameraMode {
    /// The next mode.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Chase => Self::Hood,
            Self::Hood => Self::Orbit,
            Self::Orbit => Self::Chase,
        }
    }

    /// Its name in the HUD.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Chase => "chase",
            Self::Hood => "hood",
            Self::Orbit => "orbit",
        }
    }
}

/// A car's drawn position: interpolated between two steps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    /// Centre on the ground.
    pub pos: Vec2,
    /// Heading (rad).
    pub heading: f64,
    /// Speed along the heading (m/s).
    pub speed: f64,
}

impl Pose {
    /// A car's current pose.
    #[must_use]
    pub fn of(car: &Car) -> Self {
        Self {
            pos: car.pos,
            heading: car.heading,
            speed: car.forward_speed(),
        }
    }

    /// `self` moved `t` of the way toward `other` (the heading the short way round).
    #[must_use]
    pub fn lerp(self, other: Self, t: f64) -> Self {
        Self {
            pos: self.pos.lerp(other.pos, t),
            heading: wrap_angle(wrap_angle(other.heading - self.heading).mul_add(t, self.heading)),
            speed: (other.speed - self.speed).mul_add(t, self.speed),
        }
    }

    /// The unit vector it faces, in the world.
    #[must_use]
    pub fn forward(self) -> Vec3 {
        flat(Vec2::from_angle(self.heading))
    }

    /// A point `ahead` metres in front of it, `up` metres above the ground.
    #[must_use]
    pub fn point(self, ahead: f64, up: f64) -> Vec3 {
        ground(self.pos, up).add_scaled(self.forward(), ahead)
    }
}

/// The world point of the game's ground point `point` at height `y`: `(x, y, −z)`.
///
/// This is the one mapping from the game to the 3D world (and, seen from above, the minimap).
/// The game's ground plane turns from `+x` (east) toward `+z` (north), counter-clockwise seen
/// from above, so a car's left ([`Car::left`]) is a quarter turn toward `+z`. The world
/// (`raster3d`, `world::Camera`) is right-handed with `y` up: seen from above, `+z` lies a
/// quarter turn clockwise from `+x`, to the right of a camera looking along `+x`. Placing the
/// game's north on the world's `−z` keeps the turn the same way, so what is on a car's left in
/// the game is on its left on screen; placing it on `+z` would draw the mirror image.
#[must_use]
pub const fn ground(point: Vec2, y: f64) -> Vec3 {
    Vec3::new(point.x, y, -point.z)
}

/// The world direction of the game's ground direction `direction` (level, see [`ground`]).
#[must_use]
pub const fn flat(direction: Vec2) -> Vec3 {
    ground(direction, 0.0)
}

/// The yaw (a `raster3d::Transform`'s, which turns a model's `+z` toward `+x`) that turns a
/// model's front, `+z`, to the game's ground direction `direction`. A model seen from behind
/// then has its `+x` on its left: in a right-handed world, `+z` forward and `y` up leave `−x`
/// on the right.
#[must_use]
pub fn yaw_toward(direction: Vec2) -> f64 {
    let direction = flat(direction);
    libm::atan2(direction.x, direction.z)
}

/// The yaw that turns a model's front, `+z`, to the game's `heading` ([`yaw_toward`] its
/// direction); a larger heading (a turn to the left) is a larger yaw.
#[must_use]
pub const fn heading_yaw(heading: f64) -> f64 {
    heading + std::f64::consts::FRAC_PI_2
}

/// The chase camera: an eye pulled toward a point behind and above the car by a critically
/// damped spring.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChaseRig {
    eye: Vec3,
    prev_eye: Vec3,
    velocity: Vec3,
    fov: f64,
    prev_fov: f64,
}

impl ChaseRig {
    /// A rig resting behind `car`.
    #[must_use]
    pub fn behind(car: &Car) -> Self {
        let eye = Self::wanted(Pose::of(car));
        Self {
            eye,
            prev_eye: eye,
            velocity: Vec3::ZERO,
            fov: CHASE_FOV,
            prev_fov: CHASE_FOV,
        }
    }

    /// Where the spring pulls the eye: farther back and a little higher with speed.
    fn wanted(pose: Pose) -> Vec3 {
        let speed = pose.speed.abs();
        let back = speed.mul_add(0.05, 7.0);
        pose.point(-back, speed.mul_add(0.012, 2.7))
    }

    /// Advance one simulation step of `dt` seconds after `car` moved; `steady` (reduced
    /// motion) keeps the field of view from widening with speed.
    pub fn step(&mut self, car: &Car, dt: f64, steady: bool) {
        self.prev_eye = self.eye;
        self.prev_fov = self.fov;
        let pose = Pose::of(car);
        let target = Self::wanted(pose);
        let damping = 2.0 * libm::sqrt(STIFFNESS);
        let pull = (target - self.eye).scale(STIFFNESS) - self.velocity.scale(damping);
        self.velocity = self.velocity.add_scaled(pull, dt);
        self.eye = self.eye.add_scaled(self.velocity, dt);
        // Never fall below the bonnet's height or stray far behind a crash.
        if self.eye.y < 1.2 {
            self.eye.y = 1.2;
        }
        let along = self.eye - target;
        let distance = along.length();
        if distance > 18.0 {
            self.eye = target.add_scaled(along, 18.0 / distance);
        }
        let speed = if steady {
            0.0
        } else {
            (pose.speed.abs() / FOV_SPEED).min(1.0)
        };
        let wanted_fov = CHASE_FOV_GAIN.mul_add(speed, CHASE_FOV);
        self.fov = (wanted_fov - self.fov).mul_add(4.0 * dt, self.fov);
    }

    /// Its field of view after the last step (rad).
    #[must_use]
    pub const fn fov(&self) -> f64 {
        self.fov
    }

    /// The camera `alpha` of the way from the last step to this one, looking at `pose`.
    #[must_use]
    pub fn camera(&self, alpha: f64, pose: Pose) -> Camera {
        let eye = self.prev_eye.lerp(self.eye, alpha);
        let fov = (self.fov - self.prev_fov).mul_add(alpha, self.prev_fov);
        Camera::new(eye, pose.point(5.0, 1.1))
            .fov(fov)
            .clip(NEAR, FAR)
    }
}

/// The hood camera of `pose`.
#[must_use]
pub fn hood(pose: Pose) -> Camera {
    Camera::new(pose.point(1.0, 1.25), pose.point(14.0, 1.0))
        .fov(64.0_f64.to_radians())
        .clip(NEAR, FAR)
}

/// Every camera and which one draws.
#[derive(Debug, Clone, PartialEq)]
pub struct Cameras {
    /// The drawing camera.
    pub mode: CameraMode,
    /// The chase camera.
    pub chase: ChaseRig,
    /// The orbit camera (its target follows the car).
    pub orbit: OrbitCamera,
    /// Mouse control of the orbit camera.
    pub controller: CameraController,
}

impl Cameras {
    /// Chase `car`.
    #[must_use]
    pub fn new(car: &Car) -> Self {
        Self {
            mode: CameraMode::Chase,
            chase: ChaseRig::behind(car),
            orbit: OrbitCamera {
                target: ground(car.pos, 1.0),
                yaw: 0.6,
                pitch: 0.38,
                distance: 16.0,
                fov_y: 60.0_f64.to_radians(),
            },
            controller: CameraController::new(CameraControls {
                distance: (5.0, 120.0),
                ..CameraControls::DEFAULT
            }),
        }
    }

    /// Put the chase camera back behind `car` (after a reset or a restart).
    pub fn snap(&mut self, car: &Car) {
        self.chase = ChaseRig::behind(car);
    }

    /// A mouse event for the orbit camera (wheel zooms, drags orbit); whether it moved.
    pub fn mouse(&mut self, mouse: MouseEvent) -> bool {
        self.mode == CameraMode::Orbit && self.controller.mouse(mouse, &mut self.orbit)
    }

    /// The camera that draws, `alpha` of the way between two steps, following `pose`.
    #[must_use]
    pub fn camera(&mut self, alpha: f64, pose: Pose) -> Camera {
        match self.mode {
            CameraMode::Chase => self.chase.camera(alpha, pose),
            CameraMode::Hood => hood(pose),
            CameraMode::Orbit => {
                self.orbit.target = ground(pose.pos, 1.0);
                self.orbit.camera().clip(NEAR, FAR)
            }
        }
    }
}

/// `camera` shaken by `amount` (m) at `time` (s): the eye and the target move together along a
/// few incommensurate sine waves (`libm`), so the shake is smooth and replays exactly.
#[must_use]
pub fn shaken(camera: Camera, amount: f64, time: f64) -> Camera {
    if amount <= 0.0 {
        return camera;
    }
    let wave = |a: f64, b: f64| libm::sin(time * a).mul_add(0.6, libm::sin(time * b) * 0.4);
    let offset =
        Vec3::new(wave(37.0, 53.0), wave(41.0, 29.0) * 0.7, wave(47.0, 31.0)).scale(amount);
    Camera {
        eye: camera.eye + offset,
        target: camera.target + offset.scale(0.6),
        ..camera
    }
}
