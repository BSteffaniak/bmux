//! The arcade car model and the fixed-step simulation loop.
//!
//! A car is a rigid box on the ground with a bicycle tyre model: one front and one rear axle,
//! each carrying its share of the weight. Each axle's tyres give a lateral force that grows
//! with the slip angle up to a peak and then holds (`grip × load`), so pushing past the peak
//! slides the car instead of turning it harder. The rear axle also carries the drive (rear-wheel
//! drive, limited by the engine's force and power), and both share the brakes. Longitudinal
//! and lateral force share one friction budget per axle (a friction ellipse), so full throttle
//! or a locked handbrake loosens the rear and the car drifts. Drag, rolling resistance and
//! engine braking slow it; the surface under it scales grip and rolling resistance; damage
//! saps power and grip.
//!
//! [`simulate`] advances every car by one fixed step, split into substeps short enough that no
//! car moves more than [`MAX_TRAVEL_PER_SUBSTEP`] per substep (so a car hitting a lamp post
//! at top speed stops against it instead of jumping past), resolving collisions after each
//! substep. A corner that clips an obstacle by less than one substep's travel is pushed
//! aside as a glancing contact.

use super::car::Car;
use super::city::Surface;
use super::collision::{self, Ground, Impact, Scratch};
use super::math::{Vec2, approach, floor_to_u32, wrap_angle};

/// Gravity (m/s²).
pub const GRAVITY: f64 = 9.81;
/// The slip speed floor (m/s) that keeps slip angles sane near standstill.
const MIN_SLIP_SPEED: f64 = 2.0;
/// The farthest a car moves in one substep (m).
pub const MAX_TRAVEL_PER_SUBSTEP: f64 = 0.25;
/// The most substeps one step takes.
pub const MAX_SUBSTEPS: u32 = 8;

/// The largest front wheel angle at `speed`: steering tightens as the car goes faster.
pub fn max_steer_at(car: &Car, speed: f64) -> f64 {
    car.spec.max_steer / (1.0 + speed.abs() / car.spec.steer_falloff)
}

/// Lateral tyre force for slip angle `slip` with friction budget `cap` (N), saturating at the
/// spec's peak slip angle.
fn lateral_force(slip: f64, peak: f64, cap: f64) -> f64 {
    -cap * (slip / peak).clamp(-1.0, 1.0)
}

/// The lateral budget left beside longitudinal force `along` within budget `cap` (an ellipse
/// that keeps some side grip even at full wheelspin).
fn lateral_cap(along: f64, cap: f64) -> f64 {
    if cap <= 0.0 {
        return 0.0;
    }
    let used = along / cap;
    cap * libm::sqrt((0.5 * used).mul_add(-used, 1.0).max(0.0))
}

/// Advance one car by `dt` on `surface` with its current controls (no collisions).
pub fn integrate(car: &mut Car, surface: Surface, dt: f64) {
    let spec = car.spec;
    let controls = car.controls.sanitized();
    let forward = car.forward();
    let left = forward.perp();
    let vx = car.vel.dot(forward);
    let vy = car.vel.dot(left);

    // Steering: the wheels turn toward the requested angle at a finite rate.
    let target = controls.steer * max_steer_at(car, vx);
    car.steer = approach(car.steer, target, spec.steer_rate * dt);
    let (sin_d, cos_d) = (libm::sin(car.steer), libm::cos(car.steer));

    // Grip budgets per axle.
    let health = 1.0 - car.damage.clamp(0.0, 1.0);
    let mu = spec.grip * surface.grip() * 0.15f64.mul_add(health, 0.85);
    let wheelbase = spec.wheelbase();
    let weight = spec.mass * GRAVITY;
    let cap_front = mu * weight * spec.cg_to_rear / wheelbase;
    let mut cap_rear = mu * spec.rear_grip * weight * spec.cg_to_front / wheelbase;
    if controls.handbrake {
        cap_rear *= spec.handbrake_grip;
    }

    // Longitudinal: drive, brakes (never reversing the motion within a step), handbrake.
    let direction = if vx >= 0.0 { 1.0 } else { -1.0 };
    let stop_limit = spec.mass * vx.abs() / dt;
    let power_share = 0.35f64.mul_add(health, 0.65);
    let mut drive = 0.0;
    let mut brake = controls.brake * spec.brake_force;
    if controls.reverse {
        if vx > 0.5 {
            brake = brake.max(controls.throttle * spec.brake_force);
        } else if vx > -spec.max_reverse_speed {
            drive = -controls.throttle * spec.reverse_force * power_share;
        }
    } else {
        let limit = spec.engine_force.min(spec.power / vx.abs().max(1.0));
        drive = controls.throttle * limit * power_share;
    }
    let brake = brake.min(stop_limit);
    let front_brake = -direction * brake * spec.brake_front_share;
    let mut rear_brake = -direction * brake * (1.0 - spec.brake_front_share);
    if controls.handbrake {
        rear_brake = direction.mul_add(-spec.handbrake_force.min(stop_limit), rear_brake);
    }
    let fx_front = front_brake.clamp(-cap_front, cap_front);
    let fx_rear = (drive + rear_brake).clamp(-cap_rear, cap_rear);

    // Lateral: slip angles in each axle's wheel frame.
    let front_lateral_speed = car.ang_vel.mul_add(spec.cg_to_front, vy);
    let wheel_along = vx.mul_add(cos_d, front_lateral_speed * sin_d);
    let wheel_across = (-vx).mul_add(sin_d, front_lateral_speed * cos_d);
    let slip_front = libm::atan2(wheel_across, wheel_along.abs().max(MIN_SLIP_SPEED));
    let rear_lateral_speed = (-car.ang_vel).mul_add(spec.cg_to_rear, vy);
    let slip_rear = libm::atan2(rear_lateral_speed, vx.abs().max(MIN_SLIP_SPEED));
    let side_front = lateral_force(slip_front, spec.slip_peak, lateral_cap(fx_front, cap_front));
    let side_rear = lateral_force(slip_rear, spec.slip_peak, lateral_cap(fx_rear, cap_rear));

    // Resistance.
    let mut resist = (spec.rolling * surface.rolling()).mul_add(-vx, -(spec.drag * vx * vx.abs()));
    if controls.throttle <= 0.0 {
        resist = spec.engine_braking.mul_add(-vx, resist);
    }

    // Body forces and torque (front forces act through the turned wheels).
    let front_x = fx_front.mul_add(cos_d, -(side_front * sin_d));
    let front_y = fx_front.mul_add(sin_d, side_front * cos_d);
    let fx = fx_rear + front_x + resist;
    let fy = side_rear + front_y;
    let torque = spec.yaw_damping.mul_add(
        -car.ang_vel,
        spec.cg_to_front
            .mul_add(front_y, -(spec.cg_to_rear * side_rear)),
    );

    car.vel += (forward * fx + left * fy) * (dt / spec.mass);
    car.ang_vel += torque * dt / spec.inertia();

    // Settle at standstill instead of creeping.
    if controls.throttle <= 0.0 && car.vel.length() < 0.15 && car.ang_vel.abs() < 0.3 {
        car.vel = Vec2::ZERO;
        car.ang_vel = 0.0;
    }

    car.pos += car.vel * dt;
    car.heading = wrap_angle(car.ang_vel.mul_add(dt, car.heading));
    car.surface = surface;
    car.slip = slip_rear;
}

/// How many substeps a step of `dt` needs so no car moves more than
/// [`MAX_TRAVEL_PER_SUBSTEP`] in one.
pub fn substeps(cars: &[Car], dt: f64) -> u32 {
    let fastest = cars.iter().map(Car::speed).fold(0.0, f64::max);
    let needed = libm::ceil(fastest * dt / MAX_TRAVEL_PER_SUBSTEP);
    floor_to_u32(needed, MAX_SUBSTEPS).max(1)
}

/// Advance every car one step of `dt`: integrate and resolve collisions in substeps, then
/// append this step's impacts to `impacts`.
pub fn simulate(
    cars: &mut [Car],
    ground: &impl Ground,
    dt: f64,
    scratch: &mut Scratch,
    impacts: &mut Vec<Impact>,
) {
    let count = substeps(cars, dt);
    let sub_dt = dt / f64::from(count);
    for _ in 0..count {
        for car in cars.iter_mut() {
            let surface = ground.surface_at(car.pos);
            integrate(car, surface, sub_dt);
        }
        collision::resolve(cars, ground, scratch);
    }
    for car in cars.iter_mut() {
        sanitize(car);
    }
    scratch.drain_impacts(impacts);
}

/// Recover a car whose state went non-finite (it never should): stop it where it was.
const fn sanitize(car: &mut Car) {
    if !car.pos.is_finite() {
        car.pos = car.prev_pos;
    }
    if !car.vel.is_finite() || !car.ang_vel.is_finite() || !car.heading.is_finite() {
        car.vel = Vec2::ZERO;
        car.ang_vel = 0.0;
        if !car.heading.is_finite() {
            car.heading = 0.0;
        }
    }
}
