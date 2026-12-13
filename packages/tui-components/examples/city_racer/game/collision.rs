//! Collisions: oriented boxes, separating-axis detection with a contact normal, depth and
//! point, and an impulse solver with restitution, friction and angular response.
//!
//! Cars are oriented boxes; buildings, lamps, trees and barriers are static boxes found through
//! the city's spatial grid. Each substep the solver gathers contacts (cars against each other
//! by sweep-and-prune, cars against nearby statics), applies sequential impulses (normal with
//! restitution, then Coulomb friction, both through the contact point so an off-centre hit
//! spins a car), and pushes overlapping bodies apart. Every contact with a meaningful impulse
//! becomes an [`Impact`] for sparks, sounds and damage.

use std::collections::BTreeMap;

use super::car::{Car, CarId};
use super::city::{Obstacle, ObstacleKind, Surface};
use super::math::{Aabb, Vec2};

/// An oriented box on the ground.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Obb {
    /// Centre.
    pub center: Vec2,
    /// Half extents along the box's own axes.
    pub half: Vec2,
    /// The box's axes: its local `x` (at `angle`) and local `z`.
    pub axes: [Vec2; 2],
}

impl Obb {
    /// A box centred at `center` with half extents `half`, turned by `angle`.
    pub fn new(center: Vec2, half: Vec2, angle: f64) -> Self {
        let axis = Vec2::from_angle(angle);
        Self {
            center,
            half,
            axes: [axis, axis.perp()],
        }
    }

    /// An axis-aligned box.
    pub fn aligned(aabb: Aabb) -> Self {
        Self {
            center: aabb.center(),
            half: aabb.half(),
            axes: [Vec2::new(1.0, 0.0), Vec2::new(0.0, 1.0)],
        }
    }

    /// Its four corners, counter-clockwise from the back right.
    pub fn corners(&self) -> [Vec2; 4] {
        let ex = self.axes[0] * self.half.x;
        let ez = self.axes[1] * self.half.z;
        [
            self.center - ex - ez,
            self.center + ex - ez,
            self.center + ex + ez,
            self.center - ex + ez,
        ]
    }

    /// The bounding rectangle.
    pub fn aabb(&self) -> Aabb {
        let reach = Vec2::new(
            self.half
                .x
                .mul_add(self.axes[0].x.abs(), self.half.z * self.axes[1].x.abs()),
            self.half
                .x
                .mul_add(self.axes[0].z.abs(), self.half.z * self.axes[1].z.abs()),
        );
        Aabb::around(self.center, reach)
    }

    /// Half its extent along `axis`.
    fn radius_along(&self, axis: Vec2) -> f64 {
        self.half.x.mul_add(
            self.axes[0].dot(axis).abs(),
            self.half.z * self.axes[1].dot(axis).abs(),
        )
    }

    /// Whether `point` is inside.
    pub fn contains(&self, point: Vec2) -> bool {
        let local = point - self.center;
        local.dot(self.axes[0]).abs() <= self.half.x && local.dot(self.axes[1]).abs() <= self.half.z
    }
}

/// Where and how deeply two boxes overlap.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Contact {
    /// Unit normal pointing from the first box to the second.
    pub normal: Vec2,
    /// Overlap along the normal (m).
    pub depth: f64,
    /// The contact point, halfway between the surfaces.
    pub point: Vec2,
}

/// Separating-axis test between `a` and `b`: `None` when they are apart.
pub fn obb_contact(a: &Obb, b: &Obb) -> Option<Contact> {
    let between = b.center - a.center;
    let mut best: Option<(f64, Vec2, bool)> = None;
    for (index, axis) in a.axes.iter().chain(b.axes.iter()).enumerate() {
        let distance = between.dot(*axis);
        let overlap = a.radius_along(*axis) + b.radius_along(*axis) - distance.abs();
        if overlap <= 0.0 {
            return None;
        }
        let from_a = index < 2;
        // Prefer the first box's faces on (near) ties, so a resting contact keeps its normal.
        let better = best.is_none_or(|(depth, _, _)| overlap < depth.mul_add(0.999, -1e-9));
        if better {
            let normal = if distance < 0.0 { -*axis } else { *axis };
            best = Some((overlap, normal, from_a));
        }
    }
    let (depth, normal, from_a) = best?;
    // The incident box's deepest corners into the reference box's face.
    let (reference, incident, toward) = if from_a {
        (a, b, -normal)
    } else {
        (b, a, normal)
    };
    let point = incident_point(reference, incident, toward);
    let point = if from_a {
        point + normal * (depth * 0.5)
    } else {
        point - normal * (depth * 0.5)
    };
    Some(Contact {
        normal,
        depth,
        point,
    })
}

/// The incident box's support point in `direction` (into the reference face), clipped to the
/// reference face's extent when an edge lies flat against it.
fn incident_point(reference: &Obb, incident: &Obb, direction: Vec2) -> Vec2 {
    let corners = incident.corners();
    let deepest = corners
        .iter()
        .map(|corner| corner.dot(direction))
        .fold(f64::NEG_INFINITY, f64::max);
    let mut close = corners
        .iter()
        .filter(|corner| corner.dot(direction) >= deepest - 0.02);
    let Some(first) = close.next().copied() else {
        return incident.center;
    };
    let Some(second) = close.next().copied() else {
        return first;
    };
    // An edge flat against the face: keep the part over the face.
    let tangent = direction.perp();
    let center = reference.center.dot(tangent);
    let reach = reference.radius_along(tangent);
    let clip = |point: Vec2| {
        let along = point.dot(tangent);
        point + tangent * (along.clamp(center - reach, center + reach) - along)
    };
    (clip(first) + clip(second)) * 0.5
}

/// The static world cars move through.
pub trait Ground {
    /// The surface at `point`.
    fn surface_at(&self, point: Vec2) -> Surface;
    /// Indices of obstacles that may overlap `area`, sorted and without duplicates.
    fn obstacles_near(&self, area: Aabb, out: &mut Vec<u32>);
    /// Obstacle `index`.
    fn obstacle(&self, index: u32) -> &Obstacle;
}

/// What a car hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ImpactTarget {
    /// Another car.
    Car(CarId),
    /// A static obstacle (index into the city's obstacles) and what it is.
    Obstacle(u32, ObstacleKind),
}

/// A collision this step, for effects (sparks, sounds), damage and AI reactions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Impact {
    /// The car.
    pub car: CarId,
    /// What it hit.
    pub target: ImpactTarget,
    /// Contact point.
    pub point: Vec2,
    /// Unit normal from the car toward what it hit.
    pub normal: Vec2,
    /// Total normal impulse (N·s).
    pub strength: f64,
    /// Closing speed along the normal when it began (m/s).
    pub speed: f64,
}

/// Material response between two bodies.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Material {
    restitution: f64,
    friction: f64,
}

const CAR_ON_CAR: Material = Material {
    restitution: 0.3,
    friction: 0.35,
};
const CAR_ON_WALL: Material = Material {
    restitution: 0.2,
    friction: 0.25,
};
/// Overlap allowed before positional correction acts (m).
const SLOP: f64 = 0.01;
/// Share of the remaining overlap removed per substep.
const CORRECTION: f64 = 0.8;
/// Velocity iterations per substep.
const ITERATIONS: u32 = 6;
/// Smallest impulse reported as an impact (N·s).
const REPORT_IMPULSE: f64 = 120.0;

#[derive(Debug, Clone, Copy)]
enum Other {
    Car(usize),
    Static(u32),
}

#[derive(Debug, Clone, Copy)]
struct Solving {
    a: usize,
    b: Other,
    normal: Vec2,
    depth: f64,
    point: Vec2,
    material: Material,
    normal_mass: f64,
    tangent_mass: f64,
    bounce: f64,
    closing: f64,
    normal_impulse: f64,
    tangent_impulse: f64,
}

/// Reusable buffers for the solver.
#[derive(Debug, Default, Clone)]
pub struct Scratch {
    order: Vec<(f64, usize)>,
    boxes: Vec<(Obb, Aabb)>,
    near: Vec<u32>,
    contacts: Vec<Solving>,
    impacts: BTreeMap<(CarId, ImpactTarget), Impact>,
}

impl Scratch {
    /// The impacts gathered since the last drain, in a stable order.
    pub fn drain_impacts(&mut self, out: &mut Vec<Impact>) {
        out.extend(std::mem::take(&mut self.impacts).into_values());
    }
}

fn inverse_mass(car: &Car) -> (f64, f64) {
    (1.0 / car.spec.mass, 1.0 / car.spec.inertia())
}

/// Detect and resolve every contact among `cars` and against `ground`'s obstacles.
pub fn resolve(cars: &mut [Car], ground: &impl Ground, scratch: &mut Scratch) {
    gather(cars, ground, scratch);
    if scratch.contacts.is_empty() {
        return;
    }
    let mut contacts = std::mem::take(&mut scratch.contacts);
    for contact in &mut contacts {
        prepare(cars, contact);
    }
    for _ in 0..ITERATIONS {
        for contact in &mut contacts {
            solve_velocity(cars, contact);
        }
    }
    for contact in &contacts {
        correct_position(cars, contact);
        record(cars, ground, contact, &mut scratch.impacts);
    }
    contacts.clear();
    scratch.contacts = contacts;
}

fn gather(cars: &[Car], ground: &impl Ground, scratch: &mut Scratch) {
    scratch.contacts.clear();
    scratch.boxes.clear();
    scratch.boxes.extend(cars.iter().map(|car| {
        let obb = car.obb();
        (obb, obb.aabb())
    }));
    // Cars against cars: sweep and prune along x.
    scratch.order.clear();
    scratch.order.extend(
        scratch
            .boxes
            .iter()
            .enumerate()
            .map(|(index, (_, aabb))| (aabb.min.x, index)),
    );
    scratch
        .order
        .sort_by(|left, right| left.0.total_cmp(&right.0).then(left.1.cmp(&right.1)));
    for (position, &(_, a)) in scratch.order.iter().enumerate() {
        let (obb_a, aabb_a) = scratch.boxes[a];
        for &(min_x, b) in &scratch.order[position + 1..] {
            if min_x >= aabb_a.max.x {
                break;
            }
            let (obb_b, aabb_b) = scratch.boxes[b];
            if !aabb_a.overlaps(aabb_b) {
                continue;
            }
            let (first, second, obb_first, obb_second) = if a < b {
                (a, b, obb_a, obb_b)
            } else {
                (b, a, obb_b, obb_a)
            };
            if let Some(contact) = obb_contact(&obb_first, &obb_second) {
                scratch
                    .contacts
                    .push(solving(first, Other::Car(second), contact, CAR_ON_CAR));
            }
        }
    }
    // Cars against statics.
    for (index, (obb, aabb)) in scratch.boxes.iter().enumerate() {
        ground.obstacles_near(aabb.inflate(0.05), &mut scratch.near);
        for &obstacle in &scratch.near {
            let shape = ground.obstacle(obstacle).shape;
            if let Some(contact) = obb_contact(obb, &shape) {
                scratch.contacts.push(solving(
                    index,
                    Other::Static(obstacle),
                    contact,
                    CAR_ON_WALL,
                ));
            }
        }
    }
}

const fn solving(a: usize, b: Other, contact: Contact, material: Material) -> Solving {
    Solving {
        a,
        b,
        normal: contact.normal,
        depth: contact.depth,
        point: contact.point,
        material,
        normal_mass: 0.0,
        tangent_mass: 0.0,
        bounce: 0.0,
        closing: 0.0,
        normal_impulse: 0.0,
        tangent_impulse: 0.0,
    }
}

/// The relative velocity of `b` against `a` at the contact point.
fn relative_velocity(cars: &[Car], contact: &Solving) -> Vec2 {
    let va = cars[contact.a].velocity_at(contact.point);
    let vb = match contact.b {
        Other::Car(b) => cars[b].velocity_at(contact.point),
        Other::Static(_) => Vec2::ZERO,
    };
    vb - va
}

fn prepare(cars: &[Car], contact: &mut Solving) {
    let car_a = &cars[contact.a];
    let (linear_a, angular_a) = inverse_mass(car_a);
    let ra = contact.point - car_a.pos;
    let (linear_b, angular_b, rb) = match contact.b {
        Other::Car(b) => {
            let (m, i) = inverse_mass(&cars[b]);
            (m, i, contact.point - cars[b].pos)
        }
        Other::Static(_) => (0.0, 0.0, Vec2::ZERO),
    };
    let effective = |direction: Vec2| {
        let ca = ra.cross(direction);
        let cb = rb.cross(direction);
        let k = (angular_b * cb).mul_add(cb, (angular_a * ca).mul_add(ca, linear_a + linear_b));
        if k > 0.0 { 1.0 / k } else { 0.0 }
    };
    contact.normal_mass = effective(contact.normal);
    contact.tangent_mass = effective(contact.normal.perp());
    let closing = relative_velocity(cars, contact).dot(contact.normal);
    contact.closing = (-closing).max(0.0);
    contact.bounce = if closing < -0.8 {
        -contact.material.restitution * closing
    } else {
        0.0
    };
}

fn apply(cars: &mut [Car], contact: &Solving, impulse: Vec2) {
    let car_a = &mut cars[contact.a];
    let (linear_a, angular_a) = inverse_mass(car_a);
    let ra = contact.point - car_a.pos;
    car_a.vel -= impulse * linear_a;
    car_a.ang_vel = ra.cross(impulse).mul_add(-angular_a, car_a.ang_vel);
    if let Other::Car(b) = contact.b {
        let car_b = &mut cars[b];
        let (linear_b, angular_b) = inverse_mass(car_b);
        let rb = contact.point - car_b.pos;
        car_b.vel += impulse * linear_b;
        car_b.ang_vel = rb.cross(impulse).mul_add(angular_b, car_b.ang_vel);
    }
}

fn solve_velocity(cars: &mut [Car], contact: &mut Solving) {
    // Normal: stop the approach (and bounce), never pull.
    let normal_speed = relative_velocity(cars, contact).dot(contact.normal);
    let lambda = (contact.bounce - normal_speed) * contact.normal_mass;
    let total = (contact.normal_impulse + lambda).max(0.0);
    let delta = total - contact.normal_impulse;
    contact.normal_impulse = total;
    apply(cars, contact, contact.normal * delta);
    // Friction: oppose sliding along the surface, up to mu times the normal impulse.
    let tangent = contact.normal.perp();
    let tangent_speed = relative_velocity(cars, contact).dot(tangent);
    let limit = contact.material.friction * contact.normal_impulse;
    let total = tangent_speed
        .mul_add(-contact.tangent_mass, contact.tangent_impulse)
        .clamp(-limit, limit);
    let delta = total - contact.tangent_impulse;
    contact.tangent_impulse = total;
    apply(cars, contact, tangent * delta);
}

fn correct_position(cars: &mut [Car], contact: &Solving) {
    let push = (contact.depth - SLOP).max(0.0) * CORRECTION;
    if push <= 0.0 {
        return;
    }
    let linear_a = 1.0 / cars[contact.a].spec.mass;
    let linear_b = match contact.b {
        Other::Car(b) => 1.0 / cars[b].spec.mass,
        Other::Static(_) => 0.0,
    };
    let share = push / (linear_a + linear_b);
    cars[contact.a].pos -= contact.normal * (share * linear_a);
    if let Other::Car(b) = contact.b {
        cars[b].pos += contact.normal * (share * linear_b);
    }
}

fn record(
    cars: &[Car],
    ground: &impl Ground,
    contact: &Solving,
    impacts: &mut BTreeMap<(CarId, ImpactTarget), Impact>,
) {
    if contact.normal_impulse < REPORT_IMPULSE {
        return;
    }
    let car = cars[contact.a].id;
    let target = match contact.b {
        Other::Car(b) => ImpactTarget::Car(cars[b].id),
        Other::Static(index) => ImpactTarget::Obstacle(index, ground.obstacle(index).kind),
    };
    let impact = Impact {
        car,
        target,
        point: contact.point,
        normal: contact.normal,
        strength: contact.normal_impulse,
        speed: contact.closing,
    };
    impacts
        .entry((car, target))
        .and_modify(|existing| {
            existing.strength += impact.strength;
            if impact.speed > existing.speed {
                existing.speed = impact.speed;
                existing.point = impact.point;
                existing.normal = impact.normal;
            }
        })
        .or_insert(impact);
}

/// Pairs of cars overlapping deeper than `depth` right now (tests and diagnostics).
pub fn overlapping_pairs(cars: &[Car], depth: f64) -> Vec<(CarId, CarId)> {
    let boxes: Vec<Obb> = cars.iter().map(Car::obb).collect();
    let mut pairs = Vec::new();
    for (a, box_a) in boxes.iter().enumerate() {
        for (offset, box_b) in boxes[a + 1..].iter().enumerate() {
            if box_a.aabb().overlaps(box_b.aabb())
                && obb_contact(box_a, box_b).is_some_and(|contact| contact.depth > depth)
            {
                pairs.push((cars[a].id, cars[a + 1 + offset].id));
            }
        }
    }
    pairs
}
