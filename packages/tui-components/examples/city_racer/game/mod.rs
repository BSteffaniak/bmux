//! The deterministic core of `city_racer`, independent of rendering.
//!
//! A [`World`] holds a procedural [`City`](city::City), the cars in it (the player, race
//! rivals and traffic) and the game mode, and advances in fixed steps of [`DT`] (60 Hz) with
//! [`World::step`]. Everything is a pure function of the seed and the per-step player
//! [`Controls`]: random choices come from seeded generators ([`rng`]), transcendentals from
//! `libm`, iteration orders are fixed (vectors and `BTreeMap`s), and no clock is read. The
//! same seed and the same control script therefore reach the same [`World::digest`].
//!
//! A renderer reads [`World::city`] (blocks, buildings, roads, lanes, intersections and their
//! [`signals`](city::City::signal), lamps, trees), [`World::cars`] (each with
//! [`Car::transform`]), the race state and the step's [`World::events`] (impacts for sparks
//! and sounds, checkpoints, laps). Input from a terminal goes through [`input`], which turns key
//! presses, repeats and releases into held keys and smoothed controls.

pub mod car;
pub mod city;
pub mod collision;
pub mod input;
pub mod math;
pub mod physics;
pub mod race;
pub mod rng;
pub mod traffic;

use car::{Car, CarId, CarSpec, Controls, FIRST_TRAFFIC_ID, Role};
use city::{City, CityConfig, LaneKind};
use collision::{Impact, ImpactTarget, Scratch};
use math::{Vec2, index_usize};
use race::{Mode, Phase, Race, RaceConfig, RaceEvent};
use rng::mix;
use traffic::{AgentState, Traffic, TrafficConfig, find_car};

/// Steps per second.
pub const STEP_HZ: u32 = 60;
/// The fixed step (s).
pub const DT: f64 = 1.0 / 60.0;
/// The player's car id.
pub const PLAYER: CarId = CarId(0);
/// Ticks between traffic spawner runs.
const SPAWN_INTERVAL: u64 = 15;

/// Which mode a world starts in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeConfig {
    /// Drive anywhere.
    FreeRoam,
    /// A checkpoint race.
    Race(RaceConfig),
}

/// How a world is set up.
#[derive(Debug, Clone, PartialEq)]
pub struct WorldConfig {
    /// Seed for traffic and the race (the city has its own in `city.seed`).
    pub seed: u64,
    /// The city.
    pub city: CityConfig,
    /// Traffic.
    pub traffic: TrafficConfig,
    /// The mode.
    pub mode: ModeConfig,
}

impl Default for WorldConfig {
    fn default() -> Self {
        Self {
            seed: 1,
            city: CityConfig::default(),
            traffic: TrafficConfig::default(),
            mode: ModeConfig::FreeRoam,
        }
    }
}

/// Something that happened during a step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GameEvent {
    /// A collision.
    Impact(Impact),
    /// Race progress.
    Race(RaceEvent),
    /// A traffic car appeared.
    Spawned(CarId),
    /// A traffic car was removed.
    Despawned(CarId),
}

/// The whole simulation.
#[derive(Debug, Clone)]
pub struct World {
    config: WorldConfig,
    city: City,
    cars: Vec<Car>,
    traffic: Traffic,
    mode: Mode,
    events: Vec<GameEvent>,
    tick: u64,
    scratch: Scratch,
    impacts: Vec<Impact>,
    race_events: Vec<RaceEvent>,
}

impl World {
    /// Generate the city, place the player, start the mode and fill the streets with traffic.
    pub fn new(config: WorldConfig) -> Self {
        let city = City::generate(&config.city);
        let (pos, heading) = start_position(&city);
        let player = Car::new(PLAYER, Role::Player, CarSpec::sports(), pos, heading);
        let mut cars = vec![player];
        let traffic = Traffic::new(
            config.traffic.clone(),
            mix(config.seed ^ 0x7AFF),
            FIRST_TRAFFIC_ID,
        );
        let mode = match &config.mode {
            ModeConfig::FreeRoam => Mode::FreeRoam,
            ModeConfig::Race(race) => Mode::Race(Box::new(Race::new(
                &city,
                race.clone(),
                &mut cars,
                PLAYER,
                0,
                config.seed,
            ))),
        };
        let mut world = Self {
            config,
            city,
            cars,
            traffic,
            mode,
            events: Vec::new(),
            tick: 0,
            scratch: Scratch::default(),
            impacts: Vec::new(),
            race_events: Vec::new(),
        };
        let center = world.player().pos;
        let spawned = world
            .traffic
            .spawn(&world.city, &mut world.cars, center, 20.0, 4000);
        world
            .events
            .extend(spawned.into_iter().map(GameEvent::Spawned));
        world
    }

    /// The configuration.
    pub const fn config(&self) -> &WorldConfig {
        &self.config
    }

    /// The city.
    pub const fn city(&self) -> &City {
        &self.city
    }

    /// Every car, sorted by id (the player first).
    pub fn cars(&self) -> &[Car] {
        &self.cars
    }

    /// The player's car.
    pub fn player(&self) -> &Car {
        &self.cars[0]
    }

    /// Car `id`.
    pub fn car(&self, id: CarId) -> Option<&Car> {
        find_car(&self.cars, id).map(|index| &self.cars[index])
    }

    /// Traffic.
    pub const fn traffic(&self) -> &Traffic {
        &self.traffic
    }

    /// The mode.
    pub const fn mode(&self) -> &Mode {
        &self.mode
    }

    /// The race, in race mode.
    pub fn race(&self) -> Option<&Race> {
        match &self.mode {
            Mode::Race(race) => Some(race),
            Mode::FreeRoam => None,
        }
    }

    /// What happened during the last step.
    pub fn events(&self) -> &[GameEvent] {
        &self.events
    }

    /// Steps taken.
    pub const fn tick(&self) -> u64 {
        self.tick
    }

    /// Advance one fixed step with the player's `controls`.
    pub fn step(&mut self, controls: Controls) {
        self.tick += 1;
        self.events.clear();
        for car in &mut self.cars {
            car.prev_pos = car.pos;
        }
        let live = match &self.mode {
            Mode::Race(race) => race.is_live() || self.tick >= race.start_tick,
            Mode::FreeRoam => true,
        };
        let finished = self.race().is_some_and(|race| {
            race.racers
                .first()
                .is_some_and(|player| player.finish_tick.is_some())
        });
        self.cars[0].controls = if live && !finished {
            controls
        } else {
            Controls::BRAKE
        };
        self.traffic.drive(&self.city, &mut self.cars, self.tick);
        if let Mode::Race(race) = &mut self.mode {
            race.drive(&self.city, &mut self.cars);
        }

        self.impacts.clear();
        physics::simulate(
            &mut self.cars,
            &self.city,
            DT,
            &mut self.scratch,
            &mut self.impacts,
        );
        self.apply_damage();
        self.traffic.react(&self.impacts);
        self.events
            .extend(self.impacts.iter().copied().map(GameEvent::Impact));

        if let Mode::Race(race) = &mut self.mode {
            self.race_events.clear();
            race.update(&self.cars, self.tick, &mut self.race_events);
            self.events
                .extend(self.race_events.iter().copied().map(GameEvent::Race));
        }

        if self.tick.is_multiple_of(SPAWN_INTERVAL) {
            let center = self.cars[0].pos;
            let removed = self.traffic.despawn(&mut self.cars, center);
            self.events
                .extend(removed.into_iter().map(GameEvent::Despawned));
            let min = self.traffic.config.spawn_min;
            let added = self
                .traffic
                .spawn(&self.city, &mut self.cars, center, min, 8);
            self.events
                .extend(added.into_iter().map(GameEvent::Spawned));
        }
    }

    fn apply_damage(&mut self) {
        for impact in &self.impacts {
            let mut hurt = |id: CarId| {
                if let Some(index) = find_car(&self.cars, id) {
                    let car = &mut self.cars[index];
                    // Damage grows with the velocity change beyond a light knock.
                    let change = impact.strength / car.spec.mass;
                    car.damage = (change - 2.0).max(0.0).mul_add(0.015, car.damage).min(1.0);
                }
            };
            hurt(impact.car);
            if let ImpactTarget::Car(other) = impact.target {
                hurt(other);
            }
        }
    }

    /// Move car `id` to `pos` facing `heading` at `speed` (tests, resets, scripted scenes).
    pub fn place_car(&mut self, id: CarId, pos: Vec2, heading: f64, speed: f64) {
        if let Some(index) = find_car(&self.cars, id) {
            let car = &mut self.cars[index];
            car.pos = pos;
            car.prev_pos = pos;
            car.heading = heading;
            car.vel = Vec2::from_angle(heading) * speed;
            car.ang_vel = 0.0;
            car.steer = 0.0;
        }
    }

    /// Add a traffic car on `lane` at `s` metres moving at `speed`.
    pub fn spawn_traffic(&mut self, lane: u32, s: f64, speed: f64) -> CarId {
        self.traffic
            .spawn_on_lane(&self.city, &mut self.cars, lane, s, speed)
    }

    /// Put the player back on the nearest lane facing its way, stopped.
    pub fn reset_player(&mut self) {
        let player = self.player();
        let mut scratch = Vec::new();
        let found = self
            .city
            .nearest_lane(player.pos, player.forward(), 60.0, &mut scratch)
            .or_else(|| {
                self.city
                    .nearest_lane(player.pos, -player.forward(), 60.0, &mut scratch)
            });
        if let Some((lane, s)) = found {
            let lane = &self.city.lanes[index_usize(lane)];
            let (pos, heading) = (lane.point(s), lane.tangent(s).angle());
            self.place_car(PLAYER, pos, heading, 0.0);
        }
    }

    /// A hash of the whole dynamic state, for replay checks: every car's kinematics and
    /// damage, every traffic agent's lane, plan and behaviour, and the race's phase, progress,
    /// lap times, rivals and best-lap ghost.
    pub fn digest(&self) -> u64 {
        let mut hash = Fnv::default();
        hash.u64(self.tick);
        for car in &self.cars {
            hash.u64(u64::from(car.id.0));
            for value in [
                car.pos.x,
                car.pos.z,
                car.heading,
                car.vel.x,
                car.vel.z,
                car.ang_vel,
                car.steer,
                car.damage,
            ] {
                hash.u64(value.to_bits());
            }
        }
        for agent in &self.traffic.agents {
            hash.u64(u64::from(agent.car.0));
            hash.u64(u64::from(agent.lane));
            hash.u64(agent.s.to_bits());
            for lane in agent.plan {
                hash.u64(u64::from(lane));
            }
            let (state, ticks, steer) = match agent.state {
                AgentState::Driving => (0, 0, 0.0),
                AgentState::Recovering { ticks } => (1, ticks, 0.0),
                AgentState::Reversing { ticks, steer } => (2, ticks, steer),
            };
            hash.u64(state);
            hash.u64(u64::from(ticks));
            hash.u64(steer.to_bits());
            hash.u64(u64::from(agent.stuck_ticks));
            hash.u64(u64::from(agent.idle_ticks));
            hash.u64(u64::from(agent.committed));
        }
        if let Some(race) = self.race() {
            hash.u64(match race.phase {
                Phase::Countdown => 0,
                Phase::Running => 1,
                Phase::Finished => 2,
            });
            for progress in &race.racers {
                hash.u64(u64::from(progress.car.0));
                hash.u64(u64::from(progress.next));
                hash.u64(u64::from(progress.started));
                hash.u64(u64::from(progress.laps));
                hash.u64(progress.lap_start);
                hash.u64(progress.best_lap.unwrap_or(u64::MAX));
                hash.u64(progress.finish_tick.unwrap_or(u64::MAX));
                hash.u64(progress.lap_times.len() as u64);
                for &ticks in &progress.lap_times {
                    hash.u64(ticks);
                }
            }
            for rival in &race.rivals {
                hash.u64(rival.index as u64);
                hash.u64(rival.offset.to_bits());
                hash.u64(rival.target_offset.to_bits());
                hash.u64(u64::from(rival.stuck));
                hash.u64(u64::from(rival.reversing));
            }
            if let Some(ghost) = &race.ghost {
                hash.u64(ghost.lap_ticks);
                hash.u64(ghost.samples.len() as u64);
                for sample in &ghost.samples {
                    hash.u64(sample.tick);
                    hash.u64(sample.pos.x.to_bits());
                    hash.u64(sample.pos.z.to_bits());
                    hash.u64(sample.heading.to_bits());
                }
            }
        }
        hash.0
    }
}

/// A road lane near the city's centre, a little way in.
fn start_position(city: &City) -> (Vec2, f64) {
    let center = city.bounds.center();
    let best = city
        .lanes
        .iter()
        .filter(|lane| matches!(lane.kind, LaneKind::Road { index: 0, .. }))
        .min_by(|a, b| {
            a.point(10.0)
                .distance(center)
                .total_cmp(&b.point(10.0).distance(center))
        });
    best.map_or((center, 0.0), |lane| {
        (lane.point(10.0), lane.tangent(10.0).angle())
    })
}

/// FNV-1a over 64-bit words.
struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Self {
        Self(0xCBF2_9CE4_8422_2325)
    }
}

impl Fnv {
    fn u64(&mut self, value: u64) {
        for byte in value.to_le_bytes() {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01B3);
        }
    }
}
