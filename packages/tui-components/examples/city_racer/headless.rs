//! The headless summary (`--headless [steps]`): the game core (a procedural city, 40 traffic
//! cars, a race against 5 rivals) runs for `steps` 60 Hz steps (a minute by default) with a
//! scripted player, then prints a summary and the time each step took.

use std::time::{Duration, Instant};

use crate::game::car::Controls;
use crate::game::race::{Phase, RaceConfig, RaceEvent};
use crate::game::{GameEvent, ModeConfig, World, WorldConfig};

/// A simple scripted driver: full throttle, steering toward the race's racing line.
fn script(world: &World) -> Controls {
    let player = world.player();
    let Some(race) = world.race() else {
        return Controls {
            throttle: 0.6,
            ..Controls::default()
        };
    };
    let index = race.line.nearest(player.pos, 0, race.line.points.len());
    let target = race.line.point(index + 8);
    let steer = crate::game::traffic::pursue(player, target);
    let wanted = race.line.speed(index + 2) * 0.9;
    crate::game::traffic::speed_controls(player.forward_speed(), wanted, steer)
}

/// Run `steps` steps and print the summary.
pub fn run(steps: u32) {
    let config = WorldConfig {
        seed: 42,
        mode: ModeConfig::Race(RaceConfig {
            laps: 2,
            rivals: 5,
            ..RaceConfig::default()
        }),
        ..WorldConfig::default()
    };
    let started = Instant::now();
    let mut world = World::new(config);
    let built = started.elapsed();
    let mut times = Vec::with_capacity(usize::try_from(steps).unwrap_or(0));
    let mut impacts = 0_usize;
    let mut laps = 0_usize;
    for _ in 0..steps {
        let controls = script(&world);
        let before = Instant::now();
        world.step(controls);
        times.push(before.elapsed());
        for event in world.events() {
            match event {
                GameEvent::Impact(_) => impacts += 1,
                GameEvent::Race(RaceEvent::Lap { .. }) => laps += 1,
                _ => {}
            }
        }
    }
    times.sort_unstable();
    let total: Duration = times.iter().sum();
    let mean = total / steps.max(1);
    let percentile = |p: usize| {
        times
            .get(times.len().saturating_sub(1) * p / 100)
            .copied()
            .unwrap_or_default()
    };
    let city = world.city();
    println!(
        "city: {} blocks, {} buildings, {} lamps, {} trees, {} lanes, {} obstacles (built in {built:?})",
        city.blocks.len(),
        city.buildings.len(),
        city.lamps.len(),
        city.trees.len(),
        city.lanes.len(),
        city.obstacles.len(),
    );
    println!(
        "cars: {} ({} traffic), steps: {steps}, impacts: {impacts}, laps: {laps}",
        world.cars().len(),
        world.traffic().agents.len(),
    );
    if let Some(race) = world.race() {
        let phase = match race.phase {
            Phase::Countdown => "countdown",
            Phase::Running => "running",
            Phase::Finished => "finished",
        };
        println!("race: {phase}");
        for standing in race.standings(world.cars()) {
            println!(
                "  P{} car {} laps {} next gate {}{}",
                standing.position,
                standing.car.0,
                standing.laps,
                standing.next,
                if standing.finished { " (finished)" } else { "" },
            );
        }
    }
    println!(
        "step time: mean {mean:?}, p50 {:?}, p99 {:?}, max {:?}",
        percentile(50),
        percentile(99),
        times.last().copied().unwrap_or_default(),
    );
    println!("digest: {:016x}", world.digest());
}
