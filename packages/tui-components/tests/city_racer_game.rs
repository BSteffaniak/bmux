//! The `city_racer` example's game core: city generation, car physics, collisions, traffic,
//! races, input, and deterministic replay.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

// The tests use part of the core.
#[allow(dead_code)]
#[path = "../examples/city_racer/game/mod.rs"]
mod game;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use game::car::{Car, CarId, CarSpec, Controls, Role};
use game::city::{City, CityConfig, LaneKind, Obstacle, ObstacleKind, Signal, Surface};
use game::collision::{Ground, Impact, ImpactTarget, Obb, Scratch, overlapping_pairs};
use game::input::{Control, InputState, KeyPhase, LegacyHold};
use game::math::{Aabb, Vec2, index_u32, index_usize};
use game::race::{Phase, RaceConfig, RaceEvent};
use game::rng::Rng;
use game::traffic::{AgentState, TrafficConfig};
use game::{DT, GameEvent, ModeConfig, PLAYER, World, WorldConfig};
use game::{collision, physics};

const KMH_100: f64 = 100.0 / 3.6;

fn seconds(ticks: f64) -> u32 {
    game::math::floor_to_u32(ticks * 60.0, u32::MAX)
}

// ---------------------------------------------------------------------------------------------
// City

fn city(seed: u64) -> City {
    City::generate(&CityConfig {
        seed,
        ..CityConfig::default()
    })
}

#[test]
fn city_generation_is_deterministic() {
    let first = city(7);
    assert_eq!(first, city(7));
    let other = city(8);
    assert_ne!(first.buildings, other.buildings);
    assert!(
        first.buildings.len() > 100,
        "{} buildings",
        first.buildings.len()
    );
    assert_ne!(first.lamps.len(), 0);
}

/// Points across a rectangle, edges included.
fn samples(area: Aabb) -> impl Iterator<Item = Vec2> {
    (0..=6).flat_map(move |i| {
        (0..=6).map(move |j| {
            Vec2::new(
                area.min.x + area.width() * f64::from(i) / 6.0,
                area.min.z + area.depth() * f64::from(j) / 6.0,
            )
        })
    })
}

#[test]
fn nothing_stands_on_the_roads() {
    for seed in 1..6 {
        let city = city(seed);
        for building in &city.buildings {
            let block = &city.blocks[index_usize(building.block)];
            assert!(
                block.lot.contains(building.footprint.min)
                    && block.lot.contains(building.footprint.max)
            );
            for point in samples(building.footprint) {
                assert_ne!(
                    city.surface_at(point),
                    Surface::Road,
                    "building at {point:?}"
                );
            }
        }
        for lamp in &city.lamps {
            assert_eq!(
                city.surface_at(lamp.pos),
                Surface::Kerb,
                "lamp at {:?}",
                lamp.pos
            );
        }
        for tree in &city.trees {
            assert_eq!(
                city.surface_at(tree.pos),
                Surface::Grass,
                "tree at {:?}",
                tree.pos
            );
        }
        let mut near = Vec::new();
        for road in &city.roads {
            let area = road.area();
            city.grid.obstacles(area, &mut near);
            for &index in &near {
                let obstacle = &city.obstacles[index_usize(index)];
                assert!(
                    obstacle.kind == ObstacleKind::Barrier || !obstacle.shape.aabb().overlaps(area),
                    "{:?} overlaps a road",
                    obstacle.kind
                );
            }
        }
        for intersection in &city.intersections {
            assert_eq!(city.surface_at(intersection.center), Surface::Road);
        }
    }
}

#[test]
fn lanes_are_connected() {
    let city = city(3);
    for (id, lane) in city.lanes.iter().enumerate() {
        assert!(!lane.next.is_empty(), "lane {id} leads nowhere");
        assert!(!lane.prev.is_empty(), "lane {id} has no way in");
        let end = lane.point(lane.length);
        for &next in &lane.next {
            let start = city.lanes[index_usize(next)].point(0.0);
            assert!(end.distance(start) < 1e-9, "lane {id} -> {next} jumps");
        }
        for s in [0.0, lane.length * 0.5, lane.length] {
            assert_eq!(
                city.surface_at(lane.point(s)),
                Surface::Road,
                "lane {id} leaves the road"
            );
        }
    }
    // Every lane reaches every other.
    let mut seen = BTreeSet::from([0_u32]);
    let mut queue = VecDeque::from([0_u32]);
    while let Some(lane) = queue.pop_front() {
        for &next in &city.lanes[index_usize(lane)].next {
            if seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    assert_eq!(seen.len(), city.lanes.len());
    // Road lanes only meet through junction lanes.
    for lane in &city.lanes {
        if matches!(lane.kind, LaneKind::Road { .. }) {
            for &next in &lane.next {
                assert!(matches!(
                    city.lanes[index_usize(next)].kind,
                    LaneKind::Junction { .. }
                ));
            }
        }
    }
}

#[test]
fn signals_give_one_approach_at_a_time() {
    let city = city(4);
    for (id, intersection) in city.intersections.iter().enumerate() {
        let mut green: BTreeSet<game::city::Dir> = BTreeSet::new();
        for tick in 0..2000 {
            let open: Vec<_> = intersection
                .approaches
                .iter()
                .filter(|&&dir| city.signal(index_u32(id), dir, tick) != Signal::Red)
                .collect();
            assert!(open.len() <= 1, "intersection {id} tick {tick}: {open:?}");
            green.extend(open.into_iter().copied());
        }
        assert_eq!(green.len(), intersection.approaches.len());
    }
}

#[test]
fn race_routes_follow_roads() {
    let city = city(5);
    for seed in 0..10 {
        let route = city.race_route(seed);
        assert!(route.checkpoints.len() >= 8);
        let count = route.checkpoints.len();
        for (index, checkpoint) in route.checkpoints.iter().enumerate() {
            assert_eq!(city.surface_at(checkpoint.pos), Surface::Road);
            let next = &route.checkpoints[(index + 1) % count];
            for step in 0..=10 {
                let point = checkpoint.pos.lerp(next.pos, f64::from(step) / 10.0);
                assert_eq!(
                    city.surface_at(point),
                    Surface::Road,
                    "route {seed} leaves the road"
                );
            }
        }
        assert_eq!(
            route
                .checkpoints
                .iter()
                .filter(|checkpoint| checkpoint.is_corner())
                .count(),
            4
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Physics

const fn sports_car() -> Car {
    Car::new(CarId(0), Role::Player, CarSpec::sports(), Vec2::ZERO, 0.0)
}

fn drive(car: &mut Car, controls: Controls, ticks: u32, surface: Surface) {
    car.controls = controls;
    for _ in 0..ticks {
        physics::integrate(car, surface, DT);
    }
}

const THROTTLE: Controls = Controls {
    throttle: 1.0,
    brake: 0.0,
    steer: 0.0,
    handbrake: false,
    reverse: false,
};

#[test]
fn accelerates_to_a_top_speed() {
    let mut car = sports_car();
    drive(&mut car, THROTTLE, seconds(8.0), Surface::Road);
    assert!(
        car.speed() > KMH_100,
        "0-100 km/h took over 8 s: {}",
        car.speed()
    );
    drive(&mut car, THROTTLE, seconds(50.0), Surface::Road);
    let top = car.speed();
    assert!((42.0..58.0).contains(&top), "top speed {top}");
    drive(&mut car, THROTTLE, seconds(10.0), Surface::Road);
    assert!((car.speed() - top).abs() < 0.3, "still accelerating");
    assert!(
        car.pos.z.abs() < 1e-6 && car.heading.abs() < 1e-9,
        "drifted off straight"
    );
}

#[test]
fn brakes_from_100_kmh() {
    for (surface, range) in [(Surface::Road, 30.0..55.0), (Surface::Grass, 40.0..100.0)] {
        let mut car = sports_car();
        car.vel = Vec2::new(KMH_100, 0.0);
        drive(&mut car, Controls::BRAKE, seconds(10.0), surface);
        assert!(car.speed() < 1e-9, "still moving");
        assert!(
            range.contains(&car.pos.x),
            "{surface:?}: stopped after {} m",
            car.pos.x
        );
    }
}

#[test]
fn handbrake_turns_drift() {
    let drift = |handbrake: bool| {
        let mut car = sports_car();
        car.vel = Vec2::new(25.0, 0.0);
        let controls = Controls {
            steer: 1.0,
            handbrake,
            ..Controls::default()
        };
        drive(&mut car, controls, 40, Surface::Road);
        car.drift_angle().abs()
    };
    let (with, without) = (drift(true), drift(false));
    assert!(with > 0.3, "handbrake drift angle {with}");
    assert!(with > without * 2.0, "handbrake {with} vs grip {without}");
}

#[test]
fn reverses_slowly() {
    let mut car = sports_car();
    let controls = Controls {
        throttle: 1.0,
        reverse: true,
        ..Controls::default()
    };
    drive(&mut car, controls, seconds(5.0), Surface::Road);
    let speed = car.forward_speed();
    assert!(speed < -5.0 && speed > -9.1, "reverse speed {speed}");
}

#[test]
fn the_wheel_angle_shrinks_with_speed() {
    let probe = sports_car();
    let (parked, fast) = (
        physics::max_steer_at(&probe, 0.0),
        physics::max_steer_at(&probe, 30.0),
    );
    assert!((parked - probe.spec.max_steer).abs() < 1e-12);
    assert!(
        fast < parked * 0.5,
        "{fast} rad at 30 m/s vs {parked} parked"
    );
    // Full lock at speed turns the wheels only as far as the limit.
    let mut car = sports_car();
    car.vel = Vec2::new(30.0, 0.0);
    let controls = Controls {
        throttle: 0.3,
        steer: 1.0,
        ..Controls::default()
    };
    drive(&mut car, controls, 30, Surface::Road);
    let limit = physics::max_steer_at(&car, car.forward_speed());
    assert!(car.steer > 0.0, "wheels did not turn");
    assert!(
        car.steer <= limit.mul_add(1.05, 0.01) && car.steer < parked * 0.6,
        "wheel angle {} at {} m/s",
        car.steer,
        car.forward_speed()
    );
}

#[test]
fn steering_tightens_with_speed() {
    let turn_radius = |speed: f64| {
        let mut car = sports_car();
        car.vel = Vec2::new(speed, 0.0);
        let controls = Controls {
            throttle: 0.3,
            steer: 1.0,
            ..Controls::default()
        };
        drive(&mut car, controls, seconds(2.0), Surface::Road);
        car.speed() / car.ang_vel.abs().max(1e-9)
    };
    assert!(turn_radius(30.0) > turn_radius(8.0) * 2.0);
}

// ---------------------------------------------------------------------------------------------
// Collisions

/// An open paved arena with a few obstacles.
struct Arena {
    obstacles: Vec<Obstacle>,
}

impl Arena {
    fn new(boxes: &[Aabb]) -> Self {
        Self {
            obstacles: boxes
                .iter()
                .map(|&area| Obstacle {
                    shape: Obb::aligned(area),
                    kind: ObstacleKind::Barrier,
                    height: 2.0,
                })
                .collect(),
        }
    }
}

impl Ground for Arena {
    fn surface_at(&self, _: Vec2) -> Surface {
        Surface::Road
    }

    fn obstacles_near(&self, area: Aabb, out: &mut Vec<u32>) {
        out.clear();
        out.extend(
            self.obstacles
                .iter()
                .enumerate()
                .filter(|(_, obstacle)| obstacle.shape.aabb().overlaps(area))
                .map(|(index, _)| index_u32(index)),
        );
    }

    fn obstacle(&self, index: u32) -> &Obstacle {
        &self.obstacles[index_usize(index)]
    }
}

fn moving_car(id: u32, pos: Vec2, heading: f64, speed: f64) -> Car {
    let mut car = Car::new(CarId(id), Role::Traffic, CarSpec::sports(), pos, heading);
    car.vel = Vec2::from_angle(heading) * speed;
    car.controls = Controls::default();
    car
}

fn run(cars: &mut [Car], arena: &Arena, ticks: u32) -> Vec<Impact> {
    let mut scratch = Scratch::default();
    let mut impacts = Vec::new();
    for _ in 0..ticks {
        for car in cars.iter_mut() {
            car.prev_pos = car.pos;
        }
        physics::simulate(cars, arena, DT, &mut scratch, &mut impacts);
    }
    impacts
}

#[test]
fn head_on_cars_bounce_apart() {
    let arena = Arena::new(&[]);
    let mut cars = [
        moving_car(1, Vec2::new(-12.0, 0.0), 0.0, 20.0),
        moving_car(2, Vec2::new(12.0, 0.0), std::f64::consts::PI, 20.0),
    ];
    // Up to the step of the crash: the cars must leave it moving apart at about the
    // restitution times the closing speed (0.3 × 40 m/s shared between equal cars).
    let mut impacts = Vec::new();
    for _ in 0..60 {
        impacts = run(&mut cars, &arena, 1);
        if !impacts.is_empty() {
            break;
        }
    }
    assert!(!impacts.is_empty(), "never met");
    let rebound = (cars[0].vel.x, cars[1].vel.x);
    assert!(
        rebound.0 < -4.0 && rebound.1 > 4.0,
        "no rebound: {rebound:?}"
    );
    assert!(
        rebound.0 > -8.0 && rebound.1 < 8.0,
        "rebound too lively: {rebound:?}"
    );
    impacts.extend(run(&mut cars, &arena, 89));
    let hit = impacts
        .iter()
        .find(|impact| impact.target == ImpactTarget::Car(CarId(2)))
        .expect("head-on impact");
    assert!(hit.speed > 30.0, "closing speed {}", hit.speed);
    assert!(hit.normal.x > 0.99, "normal {:?}", hit.normal);
    assert!(
        cars[0].vel.x < 0.5 && cars[1].vel.x > -0.5,
        "{:?} {:?}",
        cars[0].vel,
        cars[1].vel
    );
    assert!(cars[1].pos.x - cars[0].pos.x >= 4.3, "still overlapping");
    assert_eq!(overlapping_pairs(&cars, 0.05), []);
}

#[test]
fn t_bone_off_centre_spins_the_struck_car() {
    let arena = Arena::new(&[]);
    let north = std::f64::consts::FRAC_PI_2;
    let mut cars = [
        moving_car(1, Vec2::new(-15.0, -1.4), 0.0, 18.0),
        moving_car(2, Vec2::ZERO, north, 0.0),
    ];
    let impacts = run(&mut cars, &arena, 60);
    assert!(
        impacts
            .iter()
            .any(|impact| impact.target == ImpactTarget::Car(CarId(2)))
    );
    let turned = game::math::wrap_angle(cars[1].heading - north).abs();
    assert!(turned > 0.15, "struck car turned {turned} rad");
    assert!(cars[1].pos.x > 0.5, "struck car was not pushed");
}

#[test]
fn glancing_blow_scrapes_along_a_wall() {
    let arena = Arena::new(&[Aabb::new(Vec2::new(-50.0, 5.0), Vec2::new(300.0, 7.0))]);
    let mut cars = [moving_car(1, Vec2::ZERO, 0.1, 25.0)];
    let impacts = run(&mut cars, &arena, 120);
    assert!(
        impacts
            .iter()
            .any(|impact| matches!(impact.target, ImpactTarget::Obstacle(..)))
    );
    let car = &cars[0];
    assert!(
        car.speed() > 15.0,
        "scrape stopped the car: {}",
        car.speed()
    );
    assert!(
        car.obb().corners().iter().all(|corner| corner.z < 5.05),
        "went through the wall"
    );
    assert!(car.vel.z.abs() < 3.0, "bounced off hard: {:?}", car.vel);
}

#[test]
fn a_wall_contact_bounces_and_rubs() {
    // A car flush against a wall, sliding along it at 20 m/s and into it at 5 m/s: one
    // collision pass bounces it back at the wall restitution (0.2 × 5 m/s) and friction takes
    // some of the slide (at most 0.25 × the normal impulse).
    let spec = CarSpec::sports();
    let face = spec.width.mul_add(0.5, -0.02);
    let arena = Arena::new(&[Aabb::new(
        Vec2::new(-20.0, face),
        Vec2::new(20.0, face + 1.0),
    )]);
    let mut cars = [moving_car(1, Vec2::ZERO, 0.0, 0.0)];
    cars[0].vel = Vec2::new(20.0, 5.0);
    let mut scratch = Scratch::default();
    collision::resolve(&mut cars, &arena, &mut scratch);
    let vel = cars[0].vel;
    assert!((vel.z + 1.0).abs() < 0.05, "bounce {vel:?}");
    let slowed = 20.0 - vel.x;
    assert!(
        slowed > 0.5 && slowed <= 1.5 + 1e-6,
        "friction took {slowed} m/s"
    );
}

#[test]
fn hard_hits_damage_both_cars() {
    let mut world = free_roam(2, 0);
    let city = world.city().clone();
    let (lane_id, lane) = city
        .lanes
        .iter()
        .enumerate()
        .find(|(_, lane)| matches!(lane.kind, LaneKind::Road { .. }) && lane.length > 70.0)
        .expect("a long lane");
    let parked = world.spawn_traffic(index_u32(lane_id), 45.0, 0.0);
    let start = lane.point(10.0);
    world.place_car(PLAYER, start, lane.tangent(10.0).angle(), 30.0);
    let mut hit = false;
    for _ in 0..90 {
        world.step(Controls::default());
        hit |= world.events().iter().any(|event| {
            matches!(event, GameEvent::Impact(impact)
                if impact.car == PLAYER || impact.target == ImpactTarget::Car(PLAYER))
        });
    }
    assert!(hit, "never hit the parked car");
    let player = world.player().damage;
    let other = world.car(parked).expect("car kept").damage;
    assert!(player > 0.05 && other > 0.05, "damage {player} and {other}");
    assert!(player <= 1.0 && other <= 1.0);
}

#[test]
fn a_building_stops_a_car() {
    let arena = Arena::new(&[Aabb::new(Vec2::new(30.0, -20.0), Vec2::new(50.0, 20.0))]);
    let mut cars = [moving_car(1, Vec2::ZERO, 0.0, 25.0)];
    let impacts = run(&mut cars, &arena, 120);
    let hit = impacts
        .iter()
        .find(|impact| matches!(impact.target, ImpactTarget::Obstacle(..)));
    assert!(hit.is_some_and(|hit| hit.speed > 20.0));
    assert!(
        cars[0].pos.x + 2.2 < 30.05,
        "inside the building at {:?}",
        cars[0].pos
    );
    assert!(cars[0].speed() < 6.0, "kept {} m/s", cars[0].speed());
}

#[test]
fn nothing_tunnels_at_top_speed() {
    // A lamp post and a thin barrier, hit far faster than the car's top speed. The offset
    // cases hit the post with the car's side half: there the car overlaps the post by only a
    // few tenths of a metre across, so without substeps it would jump past it in one step
    // (1.33 m at 80 m/s) and the shallower lateral overlap would shove it aside.
    let post = Aabb::around(Vec2::new(40.0, 0.0), Vec2::new(0.2, 0.2));
    let wall = Aabb::new(Vec2::new(60.0, 2.0), Vec2::new(60.3, 8.0));
    let cases = [
        (Vec2::ZERO, 80.0, post),
        (Vec2::new(0.0, 0.7), 80.0, post),
        (Vec2::new(0.0, -0.7), 80.0, post),
        (Vec2::new(0.0, 0.9), 60.0, post),
        (Vec2::new(0.0, 5.0), 80.0, wall),
    ];
    for (start, speed, target) in cases {
        let arena = Arena::new(&[target]);
        let mut cars = [moving_car(1, start, 0.0, speed)];
        let impacts = run(&mut cars, &arena, 60);
        assert!(
            impacts.iter().any(|impact| impact.speed > speed * 0.5),
            "no hard impact from {start:?} at {speed} m/s: {impacts:?}"
        );
        let front = cars[0]
            .obb()
            .corners()
            .iter()
            .map(|corner| corner.x)
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(
            cars[0].pos.x < target.min.x && front < target.max.x + 0.05,
            "passed {target:?} from {start:?} at {speed} m/s: {:?}",
            cars[0].pos
        );
    }
}

#[test]
fn a_pileup_stays_finite() {
    let walls = [
        Aabb::new(Vec2::new(-30.0, -32.0), Vec2::new(30.0, -30.0)),
        Aabb::new(Vec2::new(-30.0, 30.0), Vec2::new(30.0, 32.0)),
        Aabb::new(Vec2::new(-32.0, -30.0), Vec2::new(-30.0, 30.0)),
        Aabb::new(Vec2::new(30.0, -30.0), Vec2::new(32.0, 30.0)),
        Aabb::around(Vec2::ZERO, Vec2::new(0.3, 0.3)),
        Aabb::around(Vec2::new(10.0, 10.0), Vec2::new(2.0, 2.0)),
    ];
    let arena = Arena::new(&walls);
    let mut rng = Rng::new(99);
    let mut cars: Vec<Car> = (0..30)
        .map(|id| {
            let pos = Vec2::new(rng.range(-26.0, 26.0), rng.range(-26.0, 26.0));
            moving_car(id, pos, rng.range(-3.2, 3.2), rng.range(0.0, 40.0))
        })
        .collect();
    let mut scratch = Scratch::default();
    let mut impacts = Vec::new();
    for _ in 0..seconds(20.0) {
        for car in &mut cars {
            car.prev_pos = car.pos;
            car.controls = Controls {
                throttle: rng.unit(),
                brake: if rng.chance(0.2) { 1.0 } else { 0.0 },
                steer: rng.range(-1.0, 1.0),
                handbrake: rng.chance(0.1),
                reverse: rng.chance(0.1),
            };
        }
        physics::simulate(&mut cars, &arena, DT, &mut scratch, &mut impacts);
    }
    assert_ne!(impacts.len(), 0);
    for car in &cars {
        assert!(
            car.pos.is_finite()
                && car.vel.is_finite()
                && car.heading.is_finite()
                && car.ang_vel.is_finite()
        );
        assert!(
            car.pos.x.abs() < 31.0 && car.pos.z.abs() < 31.0,
            "escaped the arena: {:?}",
            car.pos
        );
    }
    assert!(
        impacts
            .iter()
            .all(|impact| impact.strength.is_finite() && impact.point.is_finite())
    );
}

// ---------------------------------------------------------------------------------------------
// Traffic

fn free_roam(seed: u64, traffic: u32) -> World {
    World::new(WorldConfig {
        seed,
        traffic: TrafficConfig {
            count: traffic,
            ..TrafficConfig::default()
        },
        ..WorldConfig::default()
    })
}

#[test]
fn traffic_follows_its_lanes() {
    let mut world = free_roam(3, 40);
    assert_eq!(world.traffic().agents.len(), 40);
    let mut offsets = Vec::new();
    let mut speeds = 0.0;
    for _ in 0..seconds(20.0) {
        world.step(Controls::BRAKE);
        for agent in &world.traffic().agents {
            if agent.state == AgentState::Driving {
                offsets.push(agent.lateral.abs());
            }
        }
        speeds += world.cars()[1..].iter().map(Car::speed).sum::<f64>() / 40.0;
    }
    offsets.sort_by(f64::total_cmp);
    let mean = offsets.iter().sum::<f64>() / f64::from(index_u32(offsets.len()));
    let p95 = offsets[offsets.len() * 95 / 100];
    assert!(mean < 0.6, "mean lane offset {mean}");
    assert!(p95 < 1.5, "95th percentile lane offset {p95}");
    let mean_speed = speeds / 1200.0;
    assert!(mean_speed > 3.0, "traffic barely moves: {mean_speed} m/s");
}

#[test]
fn traffic_stops_at_a_red_light_and_goes_on_green() {
    let mut world = free_roam(2, 0);
    let player = world.player().pos;
    let city = world.city().clone();
    // A kerbside lane well away from the player whose light stays red for the approach.
    let (lane_id, lane) = city
        .lanes
        .iter()
        .enumerate()
        .find(|(_, lane)| {
            let LaneKind::Road {
                index: 0, ends_at, ..
            } = lane.kind
            else {
                return false;
            };
            let distance = lane.point(0.0).distance(player);
            (60.0..150.0).contains(&distance)
                && (1..500).all(|tick| city.signal(ends_at, lane.dir_out, tick) == Signal::Red)
        })
        .expect("a lane with a long red");
    let LaneKind::Road { ends_at, .. } = lane.kind else {
        unreachable!()
    };
    let id = world.spawn_traffic(index_u32(lane_id), lane.length - 45.0, 10.0);
    for _ in 0..450 {
        world.step(Controls::BRAKE);
    }
    let car = world.car(id).expect("car kept");
    let s = lane.project(car.pos, lane.length - 2.0);
    let to_line = lane.length - s;
    assert!(car.speed() < 0.3, "still moving at {}", car.speed());
    assert!(
        (0.2..6.0).contains(&to_line),
        "stopped {to_line} m before the junction"
    );
    // Wait for green, then it must leave the lane.
    let mut tick = world.tick();
    while city.signal(ends_at, lane.dir_out, tick) != Signal::Green {
        world.step(Controls::BRAKE);
        tick = world.tick();
    }
    for _ in 0..240 {
        world.step(Controls::BRAKE);
    }
    let agent = &world.traffic().agents[0];
    assert_ne!(agent.lane, index_u32(lane_id), "never crossed on green");
}

#[test]
fn traffic_keeps_its_distance_behind_a_stopped_car() {
    let mut world = free_roam(2, 0);
    let city = world.city().clone();
    // A long road lane: the player waits stopped in the middle, a traffic car comes up behind.
    let (lane_id, lane) = city
        .lanes
        .iter()
        .enumerate()
        .find(|(_, lane)| matches!(lane.kind, LaneKind::Road { .. }) && lane.length > 65.0)
        .expect("a long lane");
    let stop = lane.length - 12.0;
    world.place_car(PLAYER, lane.point(stop), lane.tangent(stop).angle(), 0.0);
    let follower = world.spawn_traffic(index_u32(lane_id), 5.0, lane.speed_limit);
    let mut closest = f64::INFINITY;
    for _ in 0..seconds(12.0) {
        world.step(Controls::BRAKE);
        assert!(
            !world.events().iter().any(|event| matches!(event,
                GameEvent::Impact(impact) if impact.car == follower
                    || impact.target == ImpactTarget::Car(follower))),
            "ran into the stopped car at tick {}",
            world.tick()
        );
        let car = world.car(follower).expect("car kept");
        let gap = world.player().pos.distance(car.pos)
            - f64::midpoint(car.spec.length, world.player().spec.length);
        closest = closest.min(gap);
    }
    let car = world.car(follower).expect("car kept");
    let s = lane.project(car.pos, stop - 6.0);
    assert!(s > stop - 12.0, "stopped far back, at {s} of {stop}");
    assert!(car.speed() < 0.3, "still moving at {}", car.speed());
    assert!(
        (0.8..4.5).contains(&closest),
        "closest bumper gap {closest} m"
    );
}

#[test]
fn traffic_does_not_stay_tangled() {
    let mut world = free_roam(5, 40);
    let mut tangled: BTreeMap<(CarId, CarId), u32> = BTreeMap::new();
    let mut worst = 0;
    for _ in 0..seconds(60.0) {
        world.step(Controls::BRAKE);
        let now: BTreeSet<_> = overlapping_pairs(world.cars(), 0.3).into_iter().collect();
        tangled.retain(|pair, _| now.contains(pair));
        for pair in now {
            let ticks = tangled.entry(pair).or_insert(0);
            *ticks += 1;
            worst = worst.max(*ticks);
        }
    }
    assert!(worst < 90, "two cars stayed overlapped for {worst} ticks");
    assert!(
        world
            .cars()
            .iter()
            .all(|car| car.pos.is_finite() && car.vel.is_finite())
    );
}

// ---------------------------------------------------------------------------------------------
// Races

fn race_world(laps: u32, rivals: u32, traffic: u32) -> World {
    World::new(WorldConfig {
        seed: 11,
        traffic: TrafficConfig {
            count: traffic,
            ..TrafficConfig::default()
        },
        mode: ModeConfig::Race(RaceConfig {
            laps,
            rivals,
            countdown_ticks: 30,
            route_seed: 4,
        }),
        ..WorldConfig::default()
    })
}

/// Drive the player across checkpoint `index`; returns the race events on the way, with the
/// tick of each.
fn cross_timed(world: &mut World, index: usize) -> Vec<(u64, RaceEvent)> {
    let checkpoint = world.race().expect("race").route.checkpoints[index].clone();
    world.place_car(
        PLAYER,
        checkpoint.pos - checkpoint.dir * 4.0,
        checkpoint.dir.angle(),
        12.0,
    );
    let mut events = Vec::new();
    for _ in 0..30 {
        world.step(Controls::default());
        let tick = world.tick();
        events.extend(world.events().iter().filter_map(|event| match event {
            GameEvent::Race(race) => Some((tick, *race)),
            _ => None,
        }));
    }
    events
}

/// Drive the player across checkpoint `index`; returns the race events on the way.
fn cross(world: &mut World, index: usize) -> Vec<RaceEvent> {
    cross_timed(world, index)
        .into_iter()
        .map(|(_, event)| event)
        .collect()
}

#[test]
fn laps_count_in_order_and_are_timed() {
    let mut world = race_world(2, 0, 0);
    let gates = world.race().expect("race").route.checkpoints.len();
    for _ in 0..40 {
        world.step(Controls::default());
    }
    assert_eq!(world.race().expect("race").phase, Phase::Running);
    let mut line_ticks = Vec::new();
    let mut laps = Vec::new();
    for index in (0..gates).chain(0..gates).chain([0]) {
        for (tick, event) in cross_timed(&mut world, index) {
            match event {
                RaceEvent::Checkpoint { index: 0, .. } => line_ticks.push(tick),
                RaceEvent::Lap { ticks, .. } => laps.push(ticks),
                RaceEvent::WrongCheckpoint { .. } => panic!("gate {index} refused"),
                _ => {}
            }
        }
    }
    let race = world.race().expect("race");
    assert_eq!(laps.len(), 2);
    assert_eq!(race.racers[0].laps, 2);
    assert_eq!(race.phase, Phase::Finished);
    assert_eq!(race.racers[0].lap_times, laps);
    // The first lap runs from the start signal (the grid is behind the line), later ones from
    // line to line.
    assert_eq!(laps[0], line_ticks[1] - race.start_tick);
    assert_eq!(laps[1], line_ticks[2] - line_ticks[1]);
    assert_eq!(race.racers[0].best_lap, laps.iter().copied().min());
    let ghost = race.ghost.as_ref().expect("best lap ghost");
    assert_eq!(Some(ghost.lap_ticks), race.racers[0].best_lap);
    assert!(ghost.samples.len() > 10);
    assert!(ghost.sample(ghost.lap_ticks / 2).is_some());
}

#[test]
fn checkpoints_must_be_taken_in_order() {
    let mut world = race_world(1, 0, 0);
    for _ in 0..40 {
        world.step(Controls::default());
    }
    cross(&mut world, 0);
    let events = cross(&mut world, 2);
    assert!(events.contains(&RaceEvent::WrongCheckpoint {
        car: PLAYER,
        index: 2,
        expected: 1
    }));
    assert_eq!(world.race().expect("race").racers[0].next, 1);
    cross(&mut world, 1);
    assert_eq!(world.race().expect("race").racers[0].next, 2);
}

#[test]
fn the_countdown_holds_everyone() {
    let mut world = race_world(1, 3, 0);
    let start: Vec<Vec2> = world.cars().iter().map(|car| car.pos).collect();
    for _ in 0..25 {
        world.step(THROTTLE);
    }
    for (car, before) in world.cars().iter().zip(start) {
        assert!(
            car.pos.distance(before) < 0.05,
            "car {:?} jumped the start",
            car.id
        );
    }
}

#[test]
fn rivals_race_the_route() {
    let mut world = race_world(1, 3, 0);
    let mut finishers = Vec::new();
    for _ in 0..seconds(150.0) {
        world.step(Controls::BRAKE);
        for event in world.events() {
            if let GameEvent::Race(RaceEvent::Finished { car, position, .. }) = event {
                finishers.push((*car, *position));
            }
        }
        if finishers.len() == 3 {
            break;
        }
    }
    assert_eq!(
        finishers.len(),
        3,
        "rivals finished: {finishers:?} after {} ticks",
        world.tick()
    );
    let race = world.race().expect("race");
    let standings = race.standings(world.cars());
    assert_eq!(standings.len(), 4);
    for (place, (car, position)) in finishers.iter().enumerate() {
        assert_eq!(standings[place].car, *car);
        assert_eq!(standings[place].position, *position);
    }
    assert_eq!(standings[3].car, PLAYER);
}

// ---------------------------------------------------------------------------------------------
// Input

#[test]
fn legacy_presses_hold_for_a_window() {
    let mut input = InputState::new(LegacyHold {
        first: 33,
        repeat: 6,
    });
    input.key(Control::Throttle, KeyPhase::Press, 0);
    assert!(input.held.is_held(Control::Throttle, 32));
    assert!(!input.held.is_held(Control::Throttle, 33));
    // Auto-repeat after the delay keeps it held until the repeats stop.
    for tick in (30..60).step_by(2) {
        input.key(Control::Throttle, KeyPhase::Press, tick);
    }
    assert!(input.held.is_held(Control::Throttle, 63));
    assert!(!input.held.is_held(Control::Throttle, 64));
    assert!(!input.held.tracks_releases());
}

#[test]
fn release_events_make_holds_exact() {
    let mut input = InputState::default();
    input.key(Control::Left, KeyPhase::Press, 0);
    input.key(Control::Left, KeyPhase::Release, 10);
    assert!(input.held.tracks_releases());
    assert!(!input.held.is_held(Control::Left, 11));
    input.key(Control::Left, KeyPhase::Press, 20);
    assert!(input.held.is_held(Control::Left, 5000));
    input.key(Control::Left, KeyPhase::Repeat, 5000);
    input.key(Control::Left, KeyPhase::Release, 5001);
    assert!(!input.held.is_held(Control::Left, 5001));
    // A release lost while unfocused: the front end releases everything on focus loss.
    input.key(Control::Throttle, KeyPhase::Press, 6000);
    input.release_all();
    assert!(!input.held.is_held(Control::Throttle, 6001));
    assert!(input.held.tracks_releases());
}

#[test]
fn controls_ramp_and_brake_becomes_reverse() {
    let mut input = InputState::default();
    input.key(Control::Left, KeyPhase::Press, 0);
    input.key(Control::Throttle, KeyPhase::Press, 0);
    let first = input.controls(0, DT, 0.0);
    assert!(
        first.steer > 0.0 && first.steer < 0.1,
        "steer {}",
        first.steer
    );
    let mut controls = first;
    for tick in 1..20 {
        input.key(Control::Left, KeyPhase::Repeat, tick);
        input.key(Control::Throttle, KeyPhase::Repeat, tick);
        controls = input.controls(tick, DT, 5.0);
    }
    assert!((controls.steer - 1.0).abs() < 1e-9 && (controls.throttle - 1.0).abs() < 1e-9);
    // Let go of everything, hold the brake while moving: braking, not reversing.
    input.key(Control::Left, KeyPhase::Release, 20);
    input.key(Control::Throttle, KeyPhase::Release, 20);
    input.key(Control::Brake, KeyPhase::Press, 20);
    let braking = input.controls(21, DT, 10.0);
    assert!(braking.brake > 0.0 && !braking.reverse);
    // Stopped with the brake held: reverse.
    let reversing = input.controls(22, DT, 0.0);
    assert!(reversing.reverse && reversing.throttle > 0.0 && reversing.brake < braking.brake);
}

// ---------------------------------------------------------------------------------------------
// Determinism

/// A fixed control script: throttle with braking bursts, weaving, the odd handbrake.
fn scripted(tick: u64) -> Controls {
    let t = f64::from(u32::try_from(tick).unwrap_or(0)) * DT;
    Controls {
        throttle: if tick % 600 < 450 { 1.0 } else { 0.0 },
        brake: if tick % 600 >= 480 { 1.0 } else { 0.0 },
        steer: libm::sin(t * 0.7) * 0.8,
        handbrake: tick % 900 > 870,
        reverse: false,
    }
}

#[test]
fn replays_are_deterministic() {
    let config = |seed| WorldConfig {
        seed,
        city: CityConfig {
            seed: seed ^ 5,
            ..CityConfig::default()
        },
        mode: ModeConfig::Race(RaceConfig {
            laps: 2,
            rivals: 5,
            countdown_ticks: 60,
            route_seed: seed,
        }),
        ..WorldConfig::default()
    };
    let mut first = World::new(config(21));
    let mut second = World::new(config(21));
    let mut digests = Vec::new();
    for tick in 1..=1800 {
        first.step(scripted(tick));
        second.step(scripted(tick));
        if tick % 300 == 0 {
            assert_eq!(first.digest(), second.digest(), "diverged by tick {tick}");
            digests.push(first.digest());
        }
    }
    // A copy taken mid-run continues identically.
    let mut copy = first.clone();
    for tick in 1801..=2100 {
        first.step(scripted(tick));
        copy.step(scripted(tick));
    }
    assert_eq!(first.digest(), copy.digest());
    // Another seed is another run.
    let mut other = World::new(config(22));
    for tick in 1..=300 {
        other.step(scripted(tick));
    }
    assert_ne!(other.digest(), digests[0]);
    assert!(first.cars().iter().all(|car| car.pos.is_finite()));
}
