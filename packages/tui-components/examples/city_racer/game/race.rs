//! Game modes: free roam, and checkpoint races against AI rivals.
//!
//! A race follows a [`Route`] of gates; checkpoint 0 is the start and finish line. Racers line
//! up behind it, wait out a countdown, then must cross the gates in order (a gate crossed out
//! of turn does not count). Crossing the line after every other gate completes a lap; laps are
//! timed in ticks, the best lap is kept, and the player's best lap is kept as a ghost (sampled
//! positions and headings) to race against. Rivals follow a racing line built from the route:
//! straight down the middle, wide into each corner, through a smooth arc that stays clear of
//! the kerb, and wide out. Each point of the line has a speed (from its curvature, with braking
//! zones worked backward), scaled by the rival's skill. A rival that closes on a slower car
//! picks a side with room and passes, and backs out if it gets stuck.

use super::car::{Car, CarId, CarSpec, Controls, Role};
use super::city::{Checkpoint, City, Route, Surface};
use super::math::{Vec2, floor_to_u32, index_u32, index_usize, segments_cross, wrap_angle};
use super::rng::{Rng, mix};
use super::traffic::{Ahead, car_ahead, find_car, pursue, speed_controls, speed_to_stop};

/// How a race is set up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaceConfig {
    /// Laps to finish.
    pub laps: u32,
    /// AI rivals.
    pub rivals: u32,
    /// Ticks of countdown before the start.
    pub countdown_ticks: u64,
    /// Seed for the route.
    pub route_seed: u64,
}

impl Default for RaceConfig {
    fn default() -> Self {
        Self {
            laps: 3,
            rivals: 5,
            countdown_ticks: 180,
            route_seed: 7,
        }
    }
}

/// Where a race is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Waiting for the start.
    Countdown,
    /// Racing.
    Running,
    /// Every racer has finished.
    Finished,
}

/// One racer's progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    /// The car.
    pub car: CarId,
    /// The gate it must cross next.
    pub next: u32,
    /// Whether it has crossed the start line yet.
    pub started: bool,
    /// Laps completed.
    pub laps: u32,
    /// Tick the current lap began.
    pub lap_start: u64,
    /// Completed lap times (ticks).
    pub lap_times: Vec<u64>,
    /// Best lap (ticks).
    pub best_lap: Option<u64>,
    /// Tick it finished.
    pub finish_tick: Option<u64>,
}

/// One sample of a ghost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GhostSample {
    /// Ticks since the lap began.
    pub tick: u64,
    /// Position.
    pub pos: Vec2,
    /// Heading.
    pub heading: f64,
}

/// A recorded lap to race against.
#[derive(Debug, Clone, PartialEq)]
pub struct Ghost {
    /// Samples, every [`GHOST_INTERVAL`] ticks.
    pub samples: Vec<GhostSample>,
    /// The lap's time (ticks).
    pub lap_ticks: u64,
}

/// Ticks between ghost samples.
pub const GHOST_INTERVAL: u64 = 3;
/// The longest lap a ghost records (ticks; ten minutes); a lap past it keeps a ghost of its
/// first ten minutes.
pub const MAX_GHOST_TICKS: u64 = 10 * 60 * 60;

impl Ghost {
    /// The ghost's position and heading `tick` ticks into its lap (interpolated).
    pub fn sample(&self, tick: u64) -> Option<(Vec2, f64)> {
        let after = self.samples.partition_point(|sample| sample.tick <= tick);
        let before = self.samples.get(after.checked_sub(1)?)?;
        let Some(next) = self.samples.get(after) else {
            return Some((before.pos, before.heading));
        };
        let span = u32::try_from(next.tick - before.tick).unwrap_or(1).max(1);
        let into = u32::try_from(tick - before.tick).unwrap_or(0);
        let t = f64::from(into) / f64::from(span);
        let heading = wrap_angle(next.heading - before.heading).mul_add(t, before.heading);
        Some((before.pos.lerp(next.pos, t), wrap_angle(heading)))
    }
}

/// A racer's place in the standings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    /// The car.
    pub car: CarId,
    /// 1-based position.
    pub position: u32,
    /// Laps completed.
    pub laps: u32,
    /// Its next gate.
    pub next: u32,
    /// Whether it has finished.
    pub finished: bool,
}

/// The rivals' line around the route.
#[derive(Debug, Clone, PartialEq)]
pub struct RacingLine {
    /// Points about [`LINE_SPACING`] apart, closed (the last joins the first).
    pub points: Vec<Vec2>,
    /// Target speed at each point (m/s) before skill.
    pub speeds: Vec<f64>,
}

/// Spacing of racing line points (m).
pub const LINE_SPACING: f64 = 2.0;
/// Lateral grip the line's corner speeds assume (m/s²).
const LINE_LATERAL: f64 = 8.0;
/// Braking the line's braking zones assume (m/s²).
const LINE_BRAKING: f64 = 7.0;
/// Side clearance a rival leaves when passing (m).
const PASS_MARGIN: f64 = 0.9;
/// How far off the line a rival tries after backing out of a jam (m).
const PASS_OFFSET: f64 = 3.2;
/// How fast a rival moves sideways off the line (m/s).
const OFFSET_RATE: f64 = 6.0;

impl RacingLine {
    /// The line around `route` in `city`.
    pub fn build(city: &City, route: &Route) -> Self {
        let half_road = city.road_width * 0.5;
        let mut raw = Vec::new();
        for checkpoint in &route.checkpoints {
            if checkpoint.is_corner() {
                corner_points(checkpoint, half_road, &mut raw);
            } else {
                raw.push(checkpoint.pos);
            }
        }
        let points = resample_closed(&raw, LINE_SPACING);
        let speeds = line_speeds(&points);
        Self { points, speeds }
    }

    /// Point `index` (wrapping).
    pub fn point(&self, index: usize) -> Vec2 {
        self.points[index % self.points.len()]
    }

    /// Speed at `index` (wrapping).
    pub fn speed(&self, index: usize) -> f64 {
        self.speeds[index % self.speeds.len()]
    }

    /// The unit direction of the line at `index`.
    pub fn tangent(&self, index: usize) -> Vec2 {
        (self.point(index + 1) - self.point(index + self.points.len() - 1)).normalized()
    }

    /// The point nearest `pos`, searching forward from `from` by up to `window` points.
    pub fn nearest(&self, pos: Vec2, from: usize, window: usize) -> usize {
        let mut best = (f64::INFINITY, from);
        for step in 0..window {
            let index = (from + step) % self.points.len();
            let distance = self.points[index].distance(pos);
            if distance < best.0 {
                best = (distance, index);
            }
        }
        best.1
    }
}

/// The offset beside a blocker at `blocker_offset` (`clearance` to either side) nearer
/// `current` that `usable` accepts.
fn pass_side(
    current: f64,
    blocker_offset: f64,
    clearance: f64,
    usable: impl Fn(f64) -> bool,
) -> Option<f64> {
    let mut candidates = [blocker_offset + clearance, blocker_offset - clearance];
    candidates.sort_by(|a, b| (a - current).abs().total_cmp(&(b - current).abs()));
    candidates.into_iter().find(|&candidate| usable(candidate))
}

/// Wide in, a smooth arc clear of the inside kerb, wide out.
fn corner_points(checkpoint: &Checkpoint, half_road: f64, out: &mut Vec<Vec2>) {
    let (din, dout) = (checkpoint.dir_in.vec(), checkpoint.dir_out.vec());
    let c = checkpoint.pos;
    let wide = half_road - 2.5;
    let entry = c - din * (half_road + 12.0) - dout * wide;
    let control = c + din * wide - dout * wide;
    let exit = c + dout * (half_road + 12.0) + din * wide;
    for step in 0..=12 {
        let t = f64::from(step) / 12.0;
        let u = 1.0 - t;
        out.push(entry * (u * u) + control * (2.0 * u * t) + exit * (t * t));
    }
}

fn resample_closed(raw: &[Vec2], spacing: f64) -> Vec<Vec2> {
    let mut points = Vec::new();
    let mut carry = 0.0;
    for k in 0..raw.len() {
        let (a, b) = (raw[k], raw[(k + 1) % raw.len()]);
        let length = a.distance(b);
        let count = if carry < length {
            floor_to_u32((length - carry) / spacing, u32::MAX) + 1
        } else {
            0
        };
        for step in 0..count {
            let s = f64::from(step).mul_add(spacing, carry);
            if s < length {
                points.push(a.lerp(b, s / length));
            }
        }
        carry = f64::from(count).mul_add(spacing, carry) - length;
    }
    if points.is_empty() {
        points.extend_from_slice(raw);
    }
    points
}

fn line_speeds(points: &[Vec2]) -> Vec<f64> {
    let count = points.len();
    let span = 3;
    let mut speeds: Vec<f64> = (0..count)
        .map(|index| {
            let a = points[(index + count - span % count) % count];
            let b = points[index];
            let c = points[(index + span) % count];
            let radius = circumradius(a, b, c);
            libm::sqrt(LINE_LATERAL * radius).min(60.0)
        })
        .collect();
    // Braking zones: work backward so every point can slow to the next in time.
    for _ in 0..2 {
        for index in (0..count).rev() {
            let next = speeds[(index + 1) % count];
            let ds = points[index].distance(points[(index + 1) % count]);
            speeds[index] = speeds[index].min(speed_to_stop(ds, LINE_BRAKING, next));
        }
    }
    speeds
}

fn circumradius(a: Vec2, b: Vec2, c: Vec2) -> f64 {
    let area2 = (b - a).cross(c - a).abs();
    if area2 < 1e-9 {
        return f64::INFINITY;
    }
    a.distance(b) * b.distance(c) * c.distance(a) / (2.0 * area2)
}

/// A rival's driver.
#[derive(Debug, Clone, PartialEq)]
pub struct Rival {
    /// Its car.
    pub car: CarId,
    /// Speed scale on the line (about 0.85 to 1).
    pub skill: f64,
    /// Its place on the racing line.
    pub index: usize,
    /// Lateral offset from the line (m, left positive), for passing.
    pub offset: f64,
    /// The offset it is moving toward.
    pub target_offset: f64,
    /// Ticks without progress along the line.
    pub stuck: u32,
    /// The line point where it last made progress.
    pub progress_index: usize,
    /// Ticks left reversing.
    pub reversing: u32,
}

/// A checkpoint race.
#[derive(Debug, Clone, PartialEq)]
pub struct Race {
    /// Settings.
    pub config: RaceConfig,
    /// The gates.
    pub route: Route,
    /// The rivals' line.
    pub line: RacingLine,
    /// Every racer's progress (the player first).
    pub racers: Vec<Progress>,
    /// AI drivers.
    pub rivals: Vec<Rival>,
    /// Where the race is.
    pub phase: Phase,
    /// The tick racing starts.
    pub start_tick: u64,
    /// The player's best lap, to race against.
    pub ghost: Option<Ghost>,
    recording: Vec<GhostSample>,
    finished: u32,
}

/// What a race reports from a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaceEvent {
    /// The countdown ended.
    Started,
    /// A racer crossed its next gate.
    Checkpoint {
        /// The car.
        car: CarId,
        /// The gate.
        index: u32,
    },
    /// A racer crossed a gate out of turn (it does not count).
    WrongCheckpoint {
        /// The car.
        car: CarId,
        /// The gate crossed.
        index: u32,
        /// The gate it needed.
        expected: u32,
    },
    /// A racer completed a lap.
    Lap {
        /// The car.
        car: CarId,
        /// Laps completed now.
        lap: u32,
        /// This lap's time (ticks).
        ticks: u64,
        /// Whether it is the racer's best so far.
        best: bool,
    },
    /// A racer finished.
    Finished {
        /// The car.
        car: CarId,
        /// Finishing position.
        position: u32,
        /// Total race time (ticks).
        ticks: u64,
    },
}

impl Race {
    /// Set up a race in `city` starting at `tick`: place the player (already in `cars`, id
    /// `player`) at the back of the grid and add the rivals.
    pub fn new(
        city: &City,
        config: RaceConfig,
        cars: &mut Vec<Car>,
        player: CarId,
        tick: u64,
        seed: u64,
    ) -> Self {
        let route = city.race_route(config.route_seed);
        let line = RacingLine::build(city, &route);
        let start = &route.checkpoints[0];
        let mut rng = Rng::new(mix(seed ^ 0x5A11));
        let slots = config.rivals + 1;
        let grid = |slot: u32| {
            let row = f64::from(slot / 2);
            let side = city.lane_offset(slot % 2);
            start.pos - start.dir * 7.0f64.mul_add(row, 8.0) - start.dir.perp() * side
        };
        let mut racers = Vec::new();
        let mut rivals = Vec::new();
        let heading = start.dir.angle();
        if let Some(index) = find_car(cars, player) {
            let car = &mut cars[index];
            car.pos = grid(slots - 1);
            car.prev_pos = car.pos;
            car.heading = heading;
            car.vel = Vec2::ZERO;
            car.ang_vel = 0.0;
        }
        racers.push(Progress::new(player, tick + config.countdown_ticks));
        for rival in 0..config.rivals {
            let id = CarId(player.0 + 1 + rival);
            let mut car = Car::new(
                id,
                Role::Rival(rival),
                CarSpec::sports(),
                grid(rival),
                heading,
            );
            car.paint = rng.below(1 << 16);
            let at = cars.partition_point(|car| car.id < id);
            cars.insert(at, car);
            racers.push(Progress::new(id, tick + config.countdown_ticks));
            rivals.push(Rival {
                car: id,
                skill: rng.range(0.86, 0.97),
                index: line.nearest(grid(rival), 0, line.points.len()),
                offset: 0.0,
                target_offset: 0.0,
                stuck: 0,
                progress_index: 0,
                reversing: 0,
            });
        }
        Self {
            start_tick: tick + config.countdown_ticks,
            config,
            route,
            line,
            racers,
            rivals,
            phase: Phase::Countdown,
            ghost: None,
            recording: Vec::new(),
            finished: 0,
        }
    }

    /// Whether racers may move.
    pub fn is_live(&self) -> bool {
        self.phase == Phase::Running
    }

    /// Ticks left before the start (0 once started).
    pub const fn countdown_left(&self, tick: u64) -> u64 {
        self.start_tick.saturating_sub(tick)
    }

    /// The player's ghost at `tick` (into the current lap), if a best lap exists.
    pub fn ghost_at(&self, tick: u64) -> Option<(Vec2, f64)> {
        let player = self.racers.first()?;
        self.ghost
            .as_ref()?
            .sample(tick.saturating_sub(player.lap_start))
    }

    /// Set the rivals' controls for this step.
    pub fn drive(&mut self, city: &City, cars: &mut [Car]) {
        let live = self.is_live();
        let mut commands = Vec::with_capacity(self.rivals.len());
        for rival in &mut self.rivals {
            let Some(index) = find_car(cars, rival.car) else {
                continue;
            };
            let finished = self
                .racers
                .iter()
                .any(|progress| progress.car == rival.car && progress.finish_tick.is_some());
            // Finished rivals cruise on round the route instead of stopping on the line.
            let controls = if live {
                Self::think(rival, &self.line, city, cars, index, finished)
            } else {
                Controls::BRAKE
            };
            commands.push((index, controls));
        }
        for (index, controls) in commands {
            cars[index].controls = controls;
        }
    }

    fn think(
        rival: &mut Rival,
        line: &RacingLine,
        city: &City,
        cars: &[Car],
        index: usize,
        cruise: bool,
    ) -> Controls {
        let car = &cars[index];
        let speed = car.forward_speed();
        rival.index = line.nearest(car.pos, rival.index, 24);
        if rival.reversing > 0 {
            rival.reversing -= 1;
            let to = line.point(rival.index + 6) - car.pos;
            return Controls {
                throttle: 1.0,
                steer: -to.dot(car.left()).signum(),
                reverse: true,
                ..Controls::default()
            };
        }
        let look_points = index_usize(floor_to_u32(
            0.35f64.mul_add(speed.max(0.0), 7.0) / LINE_SPACING,
            1 << 16,
        ))
        .max(2);
        let ahead_point = rival.index + look_points;
        let pace = if cruise { 0.6 } else { rival.skill };
        let mut wanted = line.speed(rival.index + 1).min(line.speed(rival.index + 4)) * pace;

        // Whether the line shifted sideways by `offset` keeps the whole car on the road.
        let margin = car.spec.width.mul_add(0.5, 0.8);
        let room = |offset: f64| {
            [rival.index, rival.index + look_points / 2, ahead_point]
                .into_iter()
                .all(|at| {
                    let across = line.tangent(at).perp();
                    let point = line.point(at) + across * offset;
                    city.surface_at(point + across * margin) == Surface::Road
                        && city.surface_at(point - across * margin) == Surface::Road
                })
        };

        // Passing: a slower car down the line (from where the car is heading sideways) is
        // passed on whichever side of it is clear, on the road, and nearer the current offset.
        let corridor = car.spec.width.mul_add(0.5, 0.5);
        let across = line.tangent(ahead_point).perp();
        let target_for = |offset: f64| line.point(ahead_point) + across * offset;
        // What is ahead along the line once the car has moved over to `offset`.
        let along = line.tangent(rival.index);
        let blocked = |offset: f64| {
            let side = along.perp() * (offset - rival.offset);
            car_ahead(cars, index, car.pos + side, along, 25.0, corridor)
        };
        if rival.target_offset != 0.0 && room(0.0) && blocked(0.0).is_none() {
            rival.target_offset = 0.0;
        }
        if let Some(ahead) = blocked(rival.target_offset) {
            let blocker_offset = (cars[ahead.index].pos - line.point(ahead_point)).dot(across);
            let clearance =
                (car.spec.width + cars[ahead.index].spec.width).mul_add(0.5, PASS_MARGIN);
            let side = (ahead.speed < wanted - 1.0)
                .then(|| {
                    pass_side(rival.offset, blocker_offset, clearance, |offset| {
                        room(offset) && blocked(offset).is_none()
                    })
                })
                .flatten();
            match side {
                Some(offset) => rival.target_offset = offset,
                None => wanted = wanted.min(speed_to_stop(ahead.gap - 3.0, 6.0, ahead.speed)),
            }
        }
        if !room(rival.target_offset) {
            rival.target_offset = 0.0;
        }
        let step = OFFSET_RATE * super::DT;
        rival.offset += (rival.target_offset - rival.offset).clamp(-step, step);
        let target = target_for(rival.offset);
        let steer = pursue(car, target);
        // Never drive into a car squarely on the lane it is moving to (a slight nudge while
        // moving over is a race).
        let side = along.perp() * (rival.target_offset - rival.offset);
        if let Some(Ahead {
            gap,
            speed: their_speed,
            ..
        }) = car_ahead(
            cars,
            index,
            car.pos + side,
            along,
            20.0,
            car.spec.width * 0.5,
        ) {
            wanted = wanted.min(speed_to_stop(gap - 1.5, 7.0, their_speed));
        }

        // Boxed in or nosed into something (no progress along the line): back out and try
        // the other side.
        if rival.index == rival.progress_index {
            rival.stuck += 1;
        } else {
            rival.stuck = 0;
            rival.progress_index = rival.index;
        }
        if rival.stuck > 120 {
            rival.stuck = 0;
            rival.reversing = 80;
            rival.target_offset = if rival.target_offset > 0.0 {
                -PASS_OFFSET
            } else {
                PASS_OFFSET
            };
        }
        speed_controls(speed, wanted, steer)
    }

    /// Check gate crossings after the cars moved this step; report what happened.
    pub fn update(&mut self, cars: &[Car], tick: u64, out: &mut Vec<RaceEvent>) {
        if self.phase == Phase::Countdown {
            if tick >= self.start_tick {
                self.phase = Phase::Running;
                out.push(RaceEvent::Started);
            } else {
                return;
            }
        }
        let count = index_u32(self.route.checkpoints.len());
        for racer in 0..self.racers.len() {
            let progress = &self.racers[racer];
            if progress.finish_tick.is_some() {
                continue;
            }
            let Some(index) = find_car(cars, progress.car) else {
                continue;
            };
            let car = &cars[index];
            let Some(crossed) = self.crossed(car) else {
                continue;
            };
            let progress = &mut self.racers[racer];
            if crossed != progress.next {
                out.push(RaceEvent::WrongCheckpoint {
                    car: progress.car,
                    index: crossed,
                    expected: progress.next,
                });
                continue;
            }
            out.push(RaceEvent::Checkpoint {
                car: progress.car,
                index: crossed,
            });
            progress.next = (crossed + 1) % count;
            if crossed != 0 {
                continue;
            }
            if !progress.started {
                progress.started = true;
                continue;
            }
            let lap_ticks = tick - progress.lap_start;
            progress.lap_start = tick;
            progress.lap_times.push(lap_ticks);
            progress.laps += 1;
            let best = progress.best_lap.is_none_or(|best| lap_ticks < best);
            if best {
                progress.best_lap = Some(lap_ticks);
            }
            let car_id = progress.car;
            let laps = progress.laps;
            out.push(RaceEvent::Lap {
                car: car_id,
                lap: laps,
                ticks: lap_ticks,
                best,
            });
            if racer == 0 {
                let samples = std::mem::take(&mut self.recording);
                if best {
                    self.ghost = Some(Ghost { samples, lap_ticks });
                }
            }
            if laps >= self.config.laps {
                self.finished += 1;
                let progress = &mut self.racers[racer];
                progress.finish_tick = Some(tick);
                out.push(RaceEvent::Finished {
                    car: car_id,
                    position: self.finished,
                    ticks: tick - self.start_tick,
                });
            }
        }
        if self
            .racers
            .iter()
            .all(|progress| progress.finish_tick.is_some())
        {
            self.phase = Phase::Finished;
        }
        self.record_ghost(cars, tick);
    }

    fn record_ghost(&mut self, cars: &[Car], tick: u64) {
        let Some(player) = self.racers.first() else {
            return;
        };
        if player.finish_tick.is_some() {
            return;
        }
        let into = tick - player.lap_start;
        // A lap slower than the best cannot replace the ghost, so stop recording it; the cap
        // bounds a first lap that never ends (a car parked mid-lap).
        let limit = player
            .best_lap
            .unwrap_or(MAX_GHOST_TICKS)
            .min(MAX_GHOST_TICKS);
        if into > limit || !into.is_multiple_of(GHOST_INTERVAL) {
            return;
        }
        if let Some(index) = find_car(cars, player.car) {
            self.recording.push(GhostSample {
                tick: into,
                pos: cars[index].pos,
                heading: cars[index].heading,
            });
        }
    }

    /// The gate `car` crossed forward this step, if any.
    fn crossed(&self, car: &Car) -> Option<u32> {
        let motion = car.pos - car.prev_pos;
        if motion.length_squared() < 1e-12 {
            return None;
        }
        self.route
            .checkpoints
            .iter()
            .enumerate()
            .find_map(|(index, checkpoint)| {
                let (a, b) = checkpoint.gate();
                (motion.dot(checkpoint.dir) > 0.0 && segments_cross(car.prev_pos, car.pos, a, b))
                    .then(|| index_u32(index))
            })
    }

    /// Everyone's place: finishers by finishing time, then by gates passed and closeness to
    /// the next gate.
    pub fn standings(&self, cars: &[Car]) -> Vec<Standing> {
        let count = self.route.checkpoints.len();
        let mut scored: Vec<(bool, u64, f64, &Progress)> = self
            .racers
            .iter()
            .map(|progress| {
                let passed = if !progress.started {
                    0
                } else if progress.next == 0 {
                    count
                } else {
                    index_usize(progress.next)
                };
                let total = index_usize(progress.laps) * count + passed;
                let next = &self.route.checkpoints[index_usize(progress.next)];
                let previous =
                    &self.route.checkpoints[(index_usize(progress.next) + count - 1) % count];
                let fraction = find_car(cars, progress.car).map_or(0.0, |index| {
                    let leg = previous.pos.distance(next.pos).max(1.0);
                    (1.0 - cars[index].pos.distance(next.pos) / leg).clamp(0.0, 1.0)
                });
                let score = f64::from(index_u32(total)) + fraction;
                (
                    progress.finish_tick.is_some(),
                    progress.finish_tick.unwrap_or(u64::MAX),
                    score,
                    progress,
                )
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(a.1.cmp(&b.1))
                .then(b.2.total_cmp(&a.2))
                .then(a.3.car.cmp(&b.3.car))
        });
        scored
            .iter()
            .enumerate()
            .map(|(place, (finished, _, _, progress))| Standing {
                car: progress.car,
                position: index_u32(place) + 1,
                laps: progress.laps,
                next: progress.next,
                finished: *finished,
            })
            .collect()
    }
}

impl Progress {
    const fn new(car: CarId, start: u64) -> Self {
        Self {
            car,
            next: 0,
            started: false,
            laps: 0,
            lap_start: start,
            lap_times: Vec::new(),
            best_lap: None,
            finish_tick: None,
        }
    }
}

/// The game mode.
#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    /// Drive anywhere.
    FreeRoam,
    /// A checkpoint race.
    Race(Box<Race>),
}
