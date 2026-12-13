//! Cars: their specification (size, mass, engine, tyres), their state on the ground plane, the
//! controls a driver (the player, traffic or a rival) applies, and the transform a renderer
//! draws.

use super::city::Surface;
use super::collision::Obb;
use super::math::{Vec2, wrap_angle};

/// A car's stable identity. The player is 0, rivals follow, traffic starts at
/// [`FIRST_TRAFFIC_ID`]; cars are kept sorted by id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CarId(pub u32);

/// The first id handed to traffic.
pub const FIRST_TRAFFIC_ID: u32 = 100;

/// Who drives a car.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The person playing.
    Player,
    /// An AI racer, numbered from 0.
    Rival(u32),
    /// City traffic.
    Traffic,
}

/// A car model: dimensions, mass and the arcade driving parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CarSpec {
    /// Body length (m).
    pub length: f64,
    /// Body width (m).
    pub width: f64,
    /// Body height (m), for rendering.
    pub height: f64,
    /// Mass (kg).
    pub mass: f64,
    /// Distance from the centre of mass to the front axle (m).
    pub cg_to_front: f64,
    /// Distance from the centre of mass to the rear axle (m).
    pub cg_to_rear: f64,
    /// Largest drive force at the rear wheels (N).
    pub engine_force: f64,
    /// Engine power (W): the drive force falls off as power / speed.
    pub power: f64,
    /// Total brake force (N).
    pub brake_force: f64,
    /// Share of braking at the front axle.
    pub brake_front_share: f64,
    /// Drive force in reverse (N).
    pub reverse_force: f64,
    /// Fastest reverse speed (m/s).
    pub max_reverse_speed: f64,
    /// Rear brake force the handbrake adds (N).
    pub handbrake_force: f64,
    /// Rear grip multiplier while the handbrake is held.
    pub handbrake_grip: f64,
    /// Aerodynamic drag coefficient (N per (m/s)²).
    pub drag: f64,
    /// Rolling resistance (N per m/s).
    pub rolling: f64,
    /// Engine braking without throttle (N per m/s).
    pub engine_braking: f64,
    /// Largest front wheel angle at standstill (rad).
    pub max_steer: f64,
    /// Speed (m/s) at which the largest wheel angle has halved.
    pub steer_falloff: f64,
    /// How fast the front wheels turn (rad/s).
    pub steer_rate: f64,
    /// Tyre friction coefficient on road.
    pub grip: f64,
    /// Rear grip relative to the front (above 1 keeps the car stable: it understeers before
    /// it spins).
    pub rear_grip: f64,
    /// Slip angle (rad) at which a tyre gives its full grip.
    pub slip_peak: f64,
    /// Yaw damping (N·m per rad/s).
    pub yaw_damping: f64,
}

impl CarSpec {
    /// The player's and rivals' car: light, rear-driven, about 46 m/s flat out.
    pub const fn sports() -> Self {
        Self {
            length: 4.4,
            width: 1.9,
            height: 1.3,
            mass: 1200.0,
            cg_to_front: 1.3,
            cg_to_rear: 1.3,
            engine_force: 5200.0,
            power: 300_000.0,
            brake_force: 10_000.0,
            brake_front_share: 0.6,
            reverse_force: 3000.0,
            max_reverse_speed: 9.0,
            handbrake_force: 4000.0,
            handbrake_grip: 0.4,
            drag: 2.2,
            rolling: 12.0,
            engine_braking: 45.0,
            max_steer: 0.6,
            steer_falloff: 18.0,
            steer_rate: 2.6,
            grip: 1.0,
            rear_grip: 1.15,
            slip_peak: 0.14,
            yaw_damping: 2500.0,
        }
    }

    /// A city sedan: heavier and gentler.
    pub const fn sedan() -> Self {
        let mut spec = Self::sports();
        spec.length = 4.6;
        spec.width = 1.85;
        spec.height = 1.5;
        spec.mass = 1400.0;
        spec.engine_force = 4200.0;
        spec.power = 100_000.0;
        spec.drag = 2.6;
        spec
    }

    /// A delivery van: long, tall and slow.
    pub const fn van() -> Self {
        let mut spec = Self::sedan();
        spec.length = 5.4;
        spec.width = 2.0;
        spec.height = 2.3;
        spec.mass = 2100.0;
        spec.engine_force = 5000.0;
        spec.power = 110_000.0;
        spec.drag = 3.4;
        spec
    }

    /// A small hatchback.
    pub const fn compact() -> Self {
        let mut spec = Self::sedan();
        spec.length = 3.8;
        spec.width = 1.7;
        spec.height = 1.45;
        spec.mass = 1050.0;
        spec.engine_force = 3400.0;
        spec.power = 70_000.0;
        spec
    }

    /// Wheelbase (m).
    pub fn wheelbase(&self) -> f64 {
        self.cg_to_front + self.cg_to_rear
    }

    /// Yaw moment of inertia of the body as a uniform box (kg·m²).
    pub fn inertia(&self) -> f64 {
        self.mass * self.length.mul_add(self.length, self.width * self.width) / 12.0
    }

    /// Half the body's length and width.
    pub const fn half_extents(&self) -> Vec2 {
        Vec2::new(self.length * 0.5, self.width * 0.5)
    }
}

/// What a driver asks of a car this step.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Controls {
    /// Accelerator, 0 to 1 (drives backward when `reverse` is set).
    pub throttle: f64,
    /// Brake pedal, 0 to 1.
    pub brake: f64,
    /// Steering, -1 (full right) to 1 (full left).
    pub steer: f64,
    /// The handbrake (locks the rear wheels and loosens their grip).
    pub handbrake: bool,
    /// Reverse gear.
    pub reverse: bool,
}

impl Controls {
    /// Full brakes, nothing else.
    pub const BRAKE: Self = Self {
        throttle: 0.0,
        brake: 1.0,
        steer: 0.0,
        handbrake: false,
        reverse: false,
    };

    /// These controls with every value finite and in range.
    pub fn sanitized(self) -> Self {
        let clean = |value: f64, low: f64| {
            if value.is_finite() {
                value.clamp(low, 1.0)
            } else {
                0.0
            }
        };
        Self {
            throttle: clean(self.throttle, 0.0),
            brake: clean(self.brake, 0.0),
            steer: clean(self.steer, -1.0),
            handbrake: self.handbrake,
            reverse: self.reverse,
        }
    }
}

/// A car in the world.
#[derive(Debug, Clone, PartialEq)]
pub struct Car {
    /// Identity.
    pub id: CarId,
    /// Who drives it.
    pub role: Role,
    /// The model.
    pub spec: CarSpec,
    /// A paint choice for the renderer.
    pub paint: u32,
    /// Centre of mass on the ground.
    pub pos: Vec2,
    /// Where it was at the start of the current step.
    pub prev_pos: Vec2,
    /// Heading (rad, from `+x` toward `+z`).
    pub heading: f64,
    /// Velocity (m/s).
    pub vel: Vec2,
    /// Yaw rate (rad/s, positive toward `+z`).
    pub ang_vel: f64,
    /// Current front wheel angle (rad, positive left).
    pub steer: f64,
    /// The controls applied this step.
    pub controls: Controls,
    /// Accumulated damage, 0 (pristine) to 1 (wrecked): less power and grip.
    pub damage: f64,
    /// The surface under the car.
    pub surface: Surface,
    /// Rear slip angle (rad): large while drifting.
    pub slip: f64,
}

impl Car {
    /// A car at rest at `pos` facing `heading`.
    pub const fn new(id: CarId, role: Role, spec: CarSpec, pos: Vec2, heading: f64) -> Self {
        Self {
            id,
            role,
            spec,
            paint: id.0,
            pos,
            prev_pos: pos,
            heading,
            vel: Vec2::ZERO,
            ang_vel: 0.0,
            steer: 0.0,
            controls: Controls::BRAKE,
            damage: 0.0,
            surface: Surface::Road,
            slip: 0.0,
        }
    }

    /// The unit vector it faces.
    pub fn forward(&self) -> Vec2 {
        Vec2::from_angle(self.heading)
    }

    /// The unit vector to its left.
    pub fn left(&self) -> Vec2 {
        self.forward().perp()
    }

    /// Speed (m/s).
    pub fn speed(&self) -> f64 {
        self.vel.length()
    }

    /// Speed along its heading (negative while reversing).
    pub fn forward_speed(&self) -> f64 {
        self.vel.dot(self.forward())
    }

    /// The angle between its heading and its velocity (0 when slow).
    pub fn drift_angle(&self) -> f64 {
        if self.speed() < 1.0 {
            0.0
        } else {
            wrap_angle(self.vel.angle() - self.heading)
        }
    }

    /// Its body as an oriented box.
    pub fn obb(&self) -> Obb {
        Obb::new(self.pos, self.spec.half_extents(), self.heading)
    }

    /// The velocity of the body point `point` (rigid body: `v + ω × r`).
    pub fn velocity_at(&self, point: Vec2) -> Vec2 {
        self.vel + (point - self.pos).perp() * self.ang_vel
    }

    /// What a renderer draws.
    pub fn transform(&self) -> CarTransform {
        CarTransform {
            id: self.id,
            role: self.role,
            paint: self.paint,
            position: self.pos,
            heading: self.heading,
            length: self.spec.length,
            width: self.spec.width,
            height: self.spec.height,
            wheel_angle: self.steer,
            speed: self.forward_speed(),
            drift_angle: self.drift_angle(),
            braking: self.controls.brake > 0.05 || self.controls.handbrake,
            reversing: self.controls.reverse,
            damage: self.damage,
        }
    }
}

/// Everything a renderer needs to draw one car.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CarTransform {
    /// Identity (stable across frames, for interpolation).
    pub id: CarId,
    /// Who drives it.
    pub role: Role,
    /// Paint choice.
    pub paint: u32,
    /// Centre on the ground.
    pub position: Vec2,
    /// Heading (rad).
    pub heading: f64,
    /// Body length (m).
    pub length: f64,
    /// Body width (m).
    pub width: f64,
    /// Body height (m).
    pub height: f64,
    /// Front wheel angle (rad).
    pub wheel_angle: f64,
    /// Speed along the heading (m/s).
    pub speed: f64,
    /// Heading-to-velocity angle (rad), for skid marks and smoke.
    pub drift_angle: f64,
    /// Brake lights.
    pub braking: bool,
    /// Reversing lights.
    pub reversing: bool,
    /// Damage, 0 to 1.
    pub damage: f64,
}
