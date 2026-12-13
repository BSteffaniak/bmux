//! City traffic: AI cars that drive the lane graph through the same physics as the player.
//!
//! Each agent tracks its lane and distance along it, plans the next two lanes (random but
//! seeded choices at each junction), and steers by pure pursuit toward a point ahead on that
//! path. Its target speed is the lane's limit, lowered before turns, before a stop line whose
//! signal is red or amber (unless it is too close to stop, when it commits), and behind any car
//! in the corridor ahead (gap keeping). After a hard knock it stops, then picks up the nearest
//! lane facing its way; if it stays stuck it reverses out. A spawner keeps the configured number
//! of cars within a ring around the player and removes those that fall far behind.

use super::car::{Car, CarId, CarSpec, Controls, Role};
use super::city::{City, LaneKind, Signal, Turn};
use super::collision::{Impact, ImpactTarget};
use super::math::{Aabb, Vec2, index_u32, index_usize};
use super::physics::max_steer_at;
use super::rng::Rng;

/// How much traffic and where.
#[derive(Debug, Clone, PartialEq)]
pub struct TrafficConfig {
    /// Cars kept near the player.
    pub count: u32,
    /// Nearest a new car appears (m).
    pub spawn_min: f64,
    /// Farthest a new car appears (m).
    pub spawn_max: f64,
    /// Cars farther than this are removed (m).
    pub despawn_distance: f64,
}

impl Default for TrafficConfig {
    fn default() -> Self {
        Self {
            count: 40,
            spawn_min: 45.0,
            spawn_max: 160.0,
            despawn_distance: 220.0,
        }
    }
}

/// What an agent is doing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AgentState {
    /// Following its lane.
    Driving,
    /// Stopped after a collision for `ticks` more ticks.
    Recovering {
        /// Ticks left.
        ticks: u32,
    },
    /// Backing out of a jam for `ticks` more ticks, steering `steer`.
    Reversing {
        /// Ticks left.
        ticks: u32,
        /// Steering while reversing.
        steer: f64,
    },
}

/// One traffic car's driver.
#[derive(Debug, Clone, PartialEq)]
pub struct Agent {
    /// Its car.
    pub car: CarId,
    /// The lane it follows.
    pub lane: u32,
    /// Distance along that lane (m).
    pub s: f64,
    /// The next two lanes.
    pub plan: [u32; 2],
    /// Current behaviour.
    pub state: AgentState,
    /// Ticks spent wanting to move but standing still.
    pub stuck_ticks: u32,
    /// Ticks since it last made progress at all (for removal of hopeless cases).
    pub idle_ticks: u32,
    /// Running an amber or red it could not stop for.
    pub committed: bool,
    /// Signed distance left of its lane (m).
    pub lateral: f64,
    rng: Rng,
}

/// Distance kept to the car ahead when stopped (m).
const MIN_GAP: f64 = 2.5;
/// Comfortable deceleration (m/s²).
const COMFORT_DECEL: f64 = 3.5;
/// Hardest deceleration it plans with (m/s²).
const HARD_DECEL: f64 = 6.5;
/// Where a car stops before the intersection box (m).
const STOP_MARGIN: f64 = 1.0;

/// A car found ahead.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ahead {
    /// Bumper-to-bumper gap (m).
    pub gap: f64,
    /// Its speed along the search direction (m/s).
    pub speed: f64,
    /// Its index in the car list.
    pub index: usize,
}

/// The car nearest ahead of `origin` along `dir` within `range` and a corridor `half_width`
/// wide, ignoring `skip` (the car searching).
pub fn car_ahead(
    cars: &[Car],
    skip: usize,
    origin: Vec2,
    dir: Vec2,
    range: f64,
    half_width: f64,
) -> Option<Ahead> {
    let me = &cars[skip];
    let mut best: Option<Ahead> = None;
    for (index, other) in cars.iter().enumerate() {
        if index == skip {
            continue;
        }
        let offset = other.pos - origin;
        let along = offset.dot(dir);
        if along <= 0.0 || along > range + other.spec.length {
            continue;
        }
        let across = offset.dot(dir.perp()).abs();
        if across > other.spec.width.mul_add(0.5, half_width) {
            continue;
        }
        let gap = along - f64::midpoint(me.spec.length, other.spec.length);
        if best.is_none_or(|current| gap < current.gap) {
            best = Some(Ahead {
                gap,
                speed: other.vel.dot(dir),
                index,
            });
        }
    }
    best
}

/// The fastest speed that still stops `gap` metres ahead at `decel`, arriving at `then`.
pub fn speed_to_stop(gap: f64, decel: f64, then: f64) -> f64 {
    libm::sqrt((2.0 * decel).mul_add(gap.max(0.0), then.max(0.0) * then.max(0.0)))
}

/// Throttle or brake toward `target` speed from `speed`.
pub fn speed_controls(speed: f64, target: f64, steer: f64) -> Controls {
    let mut controls = Controls {
        steer,
        ..Controls::default()
    };
    if target < 0.3 && speed < 1.0 {
        controls.brake = 1.0;
        return controls;
    }
    let error = target - speed;
    if error >= 0.0 {
        controls.throttle = (error * 0.4).min(1.0);
    } else {
        controls.brake = (-error * 0.35).min(1.0);
    }
    controls
}

/// Pure-pursuit steering toward `target`, as a steering input from -1 to 1.
pub fn pursue(car: &Car, target: Vec2) -> f64 {
    let to = target - car.pos;
    let distance_squared = to.length_squared().max(1.0);
    let across = to.dot(car.left());
    let curvature = 2.0 * across / distance_squared;
    let angle = libm::atan(curvature * car.spec.wheelbase());
    let speed = car.forward_speed();
    let reach = max_steer_at(car, speed);
    let steer = if car.forward_speed() < -0.5 {
        -angle / reach
    } else {
        angle / reach
    };
    steer.clamp(-1.0, 1.0)
}

/// The index of car `id` in `cars` (kept sorted by id).
pub fn find_car(cars: &[Car], id: CarId) -> Option<usize> {
    cars.binary_search_by_key(&id, |car| car.id).ok()
}

/// City traffic.
#[derive(Debug, Clone, PartialEq)]
pub struct Traffic {
    /// Settings.
    pub config: TrafficConfig,
    /// Agents, sorted by car id.
    pub agents: Vec<Agent>,
    next_id: u32,
    rng: Rng,
    scratch: Vec<u32>,
    commands: Vec<(usize, Controls)>,
}

impl Traffic {
    /// Traffic seeded by `seed`, handing out car ids from `first_id`.
    pub const fn new(config: TrafficConfig, seed: u64, first_id: u32) -> Self {
        Self {
            config,
            agents: Vec::new(),
            next_id: first_id,
            rng: Rng::new(seed),
            scratch: Vec::new(),
            commands: Vec::new(),
        }
    }

    fn choose(city: &City, lane: u32, rng: &mut Rng) -> u32 {
        let next = &city.lanes[index_usize(lane)].next;
        if next.is_empty() {
            return lane;
        }
        let pick = |rng: &mut Rng| next[index_usize(rng.below(index_u32(next.len())))];
        let first = pick(rng);
        // Lane changes through junctions are allowed but rarer: reroll them up to twice.
        let changes_lane = |id: u32| {
            let candidate = &city.lanes[index_usize(id)];
            matches!(
                candidate.kind,
                LaneKind::Junction {
                    turn: Turn::Straight,
                    ..
                }
            ) && candidate
                .next
                .first()
                .is_some_and(|&out| lane_index(city, out) != lane_index(city, lane))
        };
        let mut choice = first;
        for _ in 0..2 {
            if !changes_lane(choice) {
                break;
            }
            choice = pick(rng);
        }
        choice
    }

    /// Add a car on `lane` at `s` metres moving at `speed`; returns its id.
    pub fn spawn_on_lane(
        &mut self,
        city: &City,
        cars: &mut Vec<Car>,
        lane: u32,
        s: f64,
        speed: f64,
    ) -> CarId {
        let id = CarId(self.next_id);
        self.next_id += 1;
        let mut rng = self.rng.fork(u64::from(id.0));
        let spec = match rng.below(10) {
            0 => CarSpec::van(),
            1..=3 => CarSpec::compact(),
            _ => CarSpec::sedan(),
        };
        let lane_ref = &city.lanes[index_usize(lane)];
        let pos = lane_ref.point(s);
        let tangent = lane_ref.tangent(s);
        let mut car = Car::new(id, Role::Traffic, spec, pos, tangent.angle());
        car.vel = tangent * speed;
        car.paint = rng.below(1 << 16);
        car.controls = Controls::default();
        let first = Self::choose(city, lane, &mut rng);
        let second = Self::choose(city, first, &mut rng);
        cars.push(car);
        self.agents.push(Agent {
            car: id,
            lane,
            s,
            plan: [first, second],
            state: AgentState::Driving,
            stuck_ticks: 0,
            idle_ticks: 0,
            committed: false,
            lateral: 0.0,
            rng,
        });
        id
    }

    /// Fill up to the configured count around `center`; returns the new cars.
    pub fn spawn(
        &mut self,
        city: &City,
        cars: &mut Vec<Car>,
        center: Vec2,
        min: f64,
        attempts: u32,
    ) -> Vec<CarId> {
        let mut spawned = Vec::new();
        let reach = self.config.spawn_max;
        let mut lanes = std::mem::take(&mut self.scratch);
        city.grid
            .lanes(Aabb::around(center, Vec2::new(reach, reach)), &mut lanes);
        lanes.retain(|&id| matches!(city.lanes[index_usize(id)].kind, LaneKind::Road { .. }));
        let mut tries = 0;
        while index_u32(self.agents.len()) < self.config.count
            && tries < attempts
            && !lanes.is_empty()
        {
            tries += 1;
            let lane_id = lanes[index_usize(self.rng.below(index_u32(lanes.len())))];
            let lane = &city.lanes[index_usize(lane_id)];
            if lane.length < 12.0 {
                continue;
            }
            let s = self.rng.range(4.0, lane.length - 8.0);
            let pos = lane.point(s);
            let distance = pos.distance(center);
            if distance < min || distance > reach {
                continue;
            }
            if cars.iter().any(|car| car.pos.distance(pos) < 14.0) {
                continue;
            }
            let speed = lane.speed_limit * 0.6;
            spawned.push(self.spawn_on_lane(city, cars, lane_id, s, speed));
        }
        self.scratch = lanes;
        spawned
    }

    /// Remove cars far from `center`, and hopelessly stuck ones out of sight; returns them.
    pub fn despawn(&mut self, cars: &mut Vec<Car>, center: Vec2) -> Vec<CarId> {
        let mut removed = Vec::new();
        let far = self.config.despawn_distance;
        self.agents.retain(|agent| {
            let Some(index) = find_car(cars, agent.car) else {
                removed.push(agent.car);
                return false;
            };
            let distance = cars[index].pos.distance(center);
            let keep = distance <= far && !(agent.idle_ticks > 900 && distance > 40.0);
            if !keep {
                removed.push(agent.car);
            }
            keep
        });
        cars.retain(|car| car.role != Role::Traffic || removed.binary_search(&car.id).is_err());
        removed
    }

    /// React to this step's collisions: stop after a real knock.
    pub fn react(&mut self, impacts: &[Impact]) {
        for impact in impacts {
            let hard = impact.speed > 1.5;
            if !hard {
                continue;
            }
            let mut hit = |id: CarId| {
                if let Ok(index) = self.agents.binary_search_by_key(&id, |agent| agent.car) {
                    let agent = &mut self.agents[index];
                    if agent.state == AgentState::Driving {
                        agent.state = AgentState::Recovering {
                            ticks: 40 + agent.rng.below(30),
                        };
                    }
                }
            };
            hit(impact.car);
            if let ImpactTarget::Car(other) = impact.target {
                hit(other);
            }
        }
    }

    /// Choose every agent's controls for this step and apply them to the cars.
    pub fn drive(&mut self, city: &City, cars: &mut [Car], tick: u64) {
        let mut commands = std::mem::take(&mut self.commands);
        commands.clear();
        for agent in &mut self.agents {
            let Some(index) = find_car(cars, agent.car) else {
                continue;
            };
            let controls = Self::think(agent, city, cars, index, tick, &mut self.scratch);
            commands.push((index, controls));
        }
        for &(index, controls) in &commands {
            cars[index].controls = controls;
        }
        self.commands = commands;
    }

    fn track(agent: &mut Agent, city: &City, pos: Vec2) {
        for _ in 0..3 {
            let lane = &city.lanes[index_usize(agent.lane)];
            agent.s = lane.project(pos, agent.s);
            if agent.s < lane.length - 0.05 {
                break;
            }
            // Past the end: move onto the planned lane.
            agent.lane = agent.plan[0];
            agent.plan[0] = agent.plan[1];
            agent.plan[1] = Self::choose(city, agent.plan[0], &mut agent.rng);
            agent.s = 0.0;
            agent.committed = false;
        }
        let lane = &city.lanes[index_usize(agent.lane)];
        agent.lateral = lane.lateral(pos, agent.s);
    }

    /// The point `ahead` metres further along the agent's path.
    fn path_point(agent: &Agent, city: &City, ahead: f64) -> Vec2 {
        let mut remaining = ahead + agent.s;
        for lane_id in [agent.lane, agent.plan[0], agent.plan[1]] {
            let lane = &city.lanes[index_usize(lane_id)];
            if remaining <= lane.length {
                return lane.point(remaining);
            }
            remaining -= lane.length;
        }
        let last = &city.lanes[index_usize(agent.plan[1])];
        last.point(last.length)
    }

    /// The speed the lane allows (its limit, the next lane's, the signal at its end) and
    /// whether the car is holding for a stop line.
    fn lane_speed(agent: &mut Agent, city: &City, speed: f64, tick: u64) -> (f64, bool) {
        let lane = &city.lanes[index_usize(agent.lane)];
        let to_end = lane.length - agent.s;
        let next = &city.lanes[index_usize(agent.plan[0])];
        let mut wanted =
            lane.speed_limit
                .min(speed_to_stop(to_end, COMFORT_DECEL, next.speed_limit));
        let mut holding = false;
        if let Some(intersection) = lane.stop_at() {
            let signal = city.signal(intersection, lane.dir_out, tick);
            let distance = to_end - STOP_MARGIN;
            if signal == Signal::Green {
                agent.committed = false;
            } else if !agent.committed {
                let stopping = speed * speed / (2.0 * HARD_DECEL);
                if distance < stopping - 0.5 && speed > 2.0 {
                    agent.committed = true;
                } else if distance < 0.4 {
                    wanted = 0.0;
                    holding = true;
                } else {
                    wanted = wanted.min(speed_to_stop(distance - 0.3, COMFORT_DECEL, 0.0));
                    holding = true;
                }
            }
        }
        (wanted, holding)
    }

    fn think(
        agent: &mut Agent,
        city: &City,
        cars: &[Car],
        index: usize,
        tick: u64,
        scratch: &mut Vec<u32>,
    ) -> Controls {
        let car = &cars[index];
        let speed = car.forward_speed();
        match agent.state {
            AgentState::Recovering { ticks } => {
                agent.state = if ticks > 1 {
                    AgentState::Recovering { ticks: ticks - 1 }
                } else {
                    Self::reacquire(agent, city, car, scratch);
                    AgentState::Driving
                };
                return Controls::BRAKE;
            }
            AgentState::Reversing { ticks, steer } => {
                agent.state = if ticks > 1 {
                    AgentState::Reversing {
                        ticks: ticks - 1,
                        steer,
                    }
                } else {
                    AgentState::Recovering { ticks: 20 }
                };
                return Controls {
                    throttle: 0.6,
                    steer,
                    reverse: true,
                    ..Controls::default()
                };
            }
            AgentState::Driving => {}
        }
        Self::track(agent, city, car.pos);
        if agent.lateral.abs() > 8.0 {
            Self::reacquire(agent, city, car, scratch);
        }
        let lane = &city.lanes[index_usize(agent.lane)];

        // Target speed: the lane, the turn ahead and the signal (the car ahead comes later).
        let (mut wanted, holding) = Self::lane_speed(agent, city, speed, tick);
        let to_end = lane.length - agent.s;
        // Steer toward a point ahead on the path; while holding at a stop line, keep that point
        // in this lane so the car waits straight instead of turning in early.
        let mut look = 0.45f64.mul_add(speed.max(0.0), 5.0);
        if holding {
            look = look.min(to_end.max(2.0));
        }
        let target = Self::path_point(agent, city, look);
        let steer = pursue(car, target);
        // A sharply off-lane car (recovering) crawls back.
        if agent.lateral.abs() > 2.5 {
            wanted = wanted.min(5.0);
        }
        let heading = (target - car.pos).normalized();
        let range = 1.6f64.mul_add(speed.max(0.0), 10.0);
        let mut steer = steer;
        if let Some(Ahead {
            gap,
            speed: their_speed,
            ..
        }) = car_ahead(
            cars,
            index,
            car.pos,
            heading,
            range,
            car.spec.width.mul_add(0.5, 0.4),
        ) {
            wanted = wanted.min(speed_to_stop(gap - MIN_GAP, HARD_DECEL * 0.7, their_speed));
            if gap < 3.0 && speed - their_speed > 4.0 {
                // About to hit: brake hard and edge away.
                steer = 0.4f64
                    .mul_add(-agent.lateral.signum(), steer)
                    .clamp(-1.0, 1.0);
                wanted = 0.0;
            }
        }

        // Stuck: wants to move, isn't.
        if wanted > 2.0 && speed.abs() < 0.4 {
            agent.stuck_ticks += 1;
        } else {
            agent.stuck_ticks = 0;
        }
        if speed.abs() < 0.4 {
            agent.idle_ticks += 1;
        } else {
            agent.idle_ticks = 0;
        }
        if agent.stuck_ticks > 150 {
            agent.stuck_ticks = 0;
            let across = (target - car.pos).dot(car.left());
            agent.state = AgentState::Reversing {
                ticks: 70,
                steer: -across.signum(),
            };
        }
        speed_controls(speed, wanted, steer)
    }

    /// Pick up the nearest lane facing the car's way.
    fn reacquire(agent: &mut Agent, city: &City, car: &Car, scratch: &mut Vec<u32>) {
        if let Some((lane, s)) = city.nearest_lane(car.pos, car.forward(), 14.0, scratch) {
            agent.lane = lane;
            agent.s = s;
            agent.plan[0] = Self::choose(city, lane, &mut agent.rng);
            agent.plan[1] = Self::choose(city, agent.plan[0], &mut agent.rng);
            agent.committed = false;
            agent.lateral = city.lanes[index_usize(lane)].lateral(car.pos, s);
        }
    }
}

fn lane_index(city: &City, lane: u32) -> u32 {
    match city.lanes[index_usize(lane)].kind {
        LaneKind::Road { index, .. } => index,
        LaneKind::Junction { .. } => u32::MAX,
    }
}
