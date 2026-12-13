//! Particles and marks the game leaves in the city: sparks and debris from impacts, tyre smoke
//! and skid marks from slides, and the camera shake a hard knock adds.
//!
//! Everything advances with the simulation's fixed steps and draws its randomness from a
//! seeded `Rng`, so the same game makes the same particles (see [`Effects::digest`]); a frame
//! between two steps draws each particle that fraction of the way between its positions.

use std::collections::VecDeque;

use bmux_color::Rgb;
use bmux_tui_components::raster3d::{PointLight, Sprite, Streak};
use bmux_tui_components::world::Vec3;

use super::camera::{flat, ground};
use super::look::{Look, mix};
use crate::game::car::CarId;
use crate::game::collision::ImpactTarget;
use crate::game::math::Vec2;
use crate::game::rng::Rng;
use crate::game::{DT, GameEvent, PLAYER, World};

/// The most particles alive at once (a third with reduced motion).
const MAX_PARTICLES: usize = 900;
/// The most skid marks kept; the oldest go first.
const MAX_SKIDS: usize = 700;
/// How long a skid mark takes to fade away (ticks: twenty seconds).
pub const SKID_LIFE: u64 = 20 * 60;
/// Impacts and slides farther than this from the player leave nothing (m).
const EFFECT_DISTANCE: f64 = 110.0;
/// A speed change (m/s) in one impact that throws sparks.
const SPARKS: f64 = 1.2;
/// A speed change (m/s) in one impact that throws debris and shakes the camera.
const DEBRIS: f64 = 3.0;
/// Gravity (m/s²).
const GRAVITY: f64 = 9.81;

/// What a particle is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A bright fleck from metal scraping: fast, short-lived, bouncing.
    Spark,
    /// Tyre smoke: slow, rising, growing and thinning.
    Smoke,
    /// A small piece of a car: tumbles and settles on the ground.
    Debris,
    /// The flash of a hard knock: a bright disc for a few steps.
    Flash,
}

/// One particle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Particle {
    /// What it is.
    pub kind: Kind,
    /// Where it is, in the world (see [`ground`]).
    pub pos: Vec3,
    /// Where it was a step ago.
    pub prev: Vec3,
    /// Its velocity (m/s).
    pub vel: Vec3,
    /// Steps lived.
    pub age: u32,
    /// Steps it lives.
    pub life: u32,
    /// Its colour (debris: the car's paint).
    pub color: Rgb,
}

/// A stretch of rubber on the road.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Skid {
    /// Where it starts.
    pub from: Vec2,
    /// Where it ends.
    pub to: Vec2,
    /// The tick it was laid.
    pub born: u64,
}

/// The particles, skid marks and camera shake of a game.
#[derive(Debug, Clone, PartialEq)]
pub struct Effects {
    particles: Vec<Particle>,
    skids: VecDeque<Skid>,
    /// The rear wheels of each car sliding last step, by id.
    wheels: Vec<(CarId, [Vec2; 2])>,
    rng: Rng,
    reduced: bool,
    shake: f64,
}

impl Effects {
    /// No particles yet, drawing randomness from `seed`; `reduced` (reduced motion) spawns
    /// about a third as many particles and never shakes the camera.
    #[must_use]
    pub const fn new(seed: u64, reduced: bool) -> Self {
        Self {
            particles: Vec::new(),
            skids: VecDeque::new(),
            wheels: Vec::new(),
            rng: Rng::new(seed ^ 0x00EF_FEC7),
            reduced,
            shake: 0.0,
        }
    }

    /// The particles alive.
    #[must_use]
    pub fn particles(&self) -> &[Particle] {
        &self.particles
    }

    /// The skid marks, oldest first.
    #[must_use]
    pub const fn skids(&self) -> &VecDeque<Skid> {
        &self.skids
    }

    /// The camera shake's strength now (m of eye movement at most).
    #[must_use]
    pub const fn shake(&self) -> f64 {
        self.shake
    }

    /// A hash of every particle, skid mark and the shake, for determinism tests.
    #[must_use]
    pub fn digest(&self) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |value: u64| {
            for byte in value.to_le_bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            }
        };
        for particle in &self.particles {
            feed(particle.kind as u64);
            for value in [particle.pos, particle.vel] {
                feed(value.x.to_bits());
                feed(value.y.to_bits());
                feed(value.z.to_bits());
            }
            feed(u64::from(particle.age) << 32 | u64::from(particle.life));
        }
        for skid in &self.skids {
            for value in [skid.from.x, skid.from.z, skid.to.x, skid.to.z] {
                feed(value.to_bits());
            }
            feed(skid.born);
        }
        feed(self.shake.to_bits());
        hash
    }

    const fn budget(&self) -> usize {
        if self.reduced {
            MAX_PARTICLES / 3
        } else {
            MAX_PARTICLES
        }
    }

    /// How many of `count` to spawn (a third with reduced motion, at least one).
    const fn scaled(&self, count: u32) -> u32 {
        if self.reduced {
            count.div_ceil(3)
        } else {
            count
        }
    }

    fn spawn(&mut self, particle: Particle) {
        if self.particles.len() < self.budget() {
            self.particles.push(particle);
        }
    }

    /// Advance one step after `world` stepped: spawn from its impacts and slides (`paint`
    /// gives a car's colour, for its debris), move and age every particle, fade the shake.
    pub fn step(&mut self, world: &World, paint: impl Fn(CarId) -> Rgb) {
        let player = world.player().pos;
        let tick = world.tick();
        for event in world.events() {
            let GameEvent::Impact(impact) = event else {
                continue;
            };
            if impact.point.distance(player) > EFFECT_DISTANCE {
                continue;
            }
            let Some(car) = world.car(impact.car) else {
                continue;
            };
            let change = impact.strength / car.spec.mass;
            if change < SPARKS {
                continue;
            }
            self.sparks(impact.point, impact.normal, change);
            if change >= DEBRIS {
                let pos = ground(impact.point, 1.0);
                self.spawn(Particle {
                    kind: Kind::Flash,
                    pos,
                    prev: pos,
                    vel: Vec3::ZERO,
                    age: 0,
                    // A sixth of a second: long enough to be seen at 30 frames a second.
                    life: 10,
                    color: Rgb::new(255, 248, 210),
                });
                self.debris(impact.point, impact.normal, change, paint(impact.car));
                let ours = impact.car == PLAYER || impact.target == ImpactTarget::Car(PLAYER);
                if ours && !self.reduced {
                    self.shake = (change * 0.035).mul_add(1.0, self.shake).min(0.6);
                }
            }
        }
        self.slides(world, tick);
        for particle in &mut self.particles {
            move_particle(particle);
        }
        self.particles
            .retain(|particle| particle.age < particle.life);
        while self
            .skids
            .front()
            .is_some_and(|skid| tick.saturating_sub(skid.born) >= SKID_LIFE)
        {
            self.skids.pop_front();
        }
        self.shake = if self.shake < 0.005 {
            0.0
        } else {
            self.shake * 0.88
        };
    }

    /// Sparks thrown back from `point`, away from what was hit (`normal` points at it).
    fn sparks(&mut self, point: Vec2, normal: Vec2, change: f64) {
        // A whole number of sparks, 6 to 60 (a third of that in reduced motion).
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let count = self.scaled((change * 8.0).clamp(6.0, 60.0) as u32);
        let away = -normal;
        let along = normal.perp();
        for _ in 0..count {
            let speed = self.rng.range(3.0, change.mul_add(1.2, 6.0));
            let side = self.rng.range(-1.2, 1.2);
            let dir = (away + along * side).normalized();
            let pos = ground(point, self.rng.range(0.25, 0.8));
            let vel = flat(dir * speed) + Vec3::Y.scale(self.rng.range(1.5, 5.5));
            // 0.25 to 0.75 s.
            let life = 15 + self.rng.below(30);
            self.spawn(Particle {
                kind: Kind::Spark,
                pos,
                prev: pos,
                vel,
                age: 0,
                life,
                color: Rgb::new(255, 236, 160),
            });
        }
    }

    /// Pieces of the car (`color`) knocked loose at `point`.
    fn debris(&mut self, point: Vec2, normal: Vec2, change: f64, color: Rgb) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let count = self.scaled((change * 1.5).clamp(3.0, 14.0) as u32);
        for k in 0..count {
            let angle = self.rng.range(0.0, std::f64::consts::TAU);
            let spread = Vec2::from_angle(angle) * self.rng.range(0.5, 2.5) - normal * 1.5;
            let pos = ground(point, self.rng.range(0.3, 0.9));
            let vel = flat(spread) + Vec3::Y.scale(self.rng.range(1.5, 4.0));
            let color = if k % 3 == 2 {
                Rgb::new(40, 40, 44)
            } else {
                color
            };
            // Three to five seconds, settling on the ground.
            let life = 180 + self.rng.below(120);
            self.spawn(Particle {
                kind: Kind::Debris,
                pos,
                prev: pos,
                vel,
                age: 0,
                life,
                color,
            });
        }
    }

    /// Skid marks and smoke from every car sliding near the player.
    fn slides(&mut self, world: &World, tick: u64) {
        let player = world.player().pos;
        let mut sliding = Vec::new();
        for car in world.cars() {
            if car.pos.distance(player) > EFFECT_DISTANCE {
                continue;
            }
            let transform = car.transform();
            let speed = car.speed();
            let slide = (transform.drift_angle.abs() > 0.14 && speed > 5.0)
                || (car.controls.handbrake && speed > 3.0);
            if !slide {
                continue;
            }
            let forward = Vec2::from_angle(car.heading);
            let right = -forward.perp();
            let back = car.pos - forward * (transform.length * 0.32);
            let half = transform.width.mul_add(0.5, -0.12);
            let wheels = [back - right * half, back + right * half];
            let found = self
                .wheels
                .binary_search_by(|(id, _)| id.cmp(&car.id))
                .ok()
                .map(|index| self.wheels[index].1);
            if let Some(last) = found {
                for (from, to) in last.into_iter().zip(wheels) {
                    if from.distance(to) > 0.05 && from.distance(to) < 3.0 {
                        if self.skids.len() >= MAX_SKIDS {
                            self.skids.pop_front();
                        }
                        self.skids.push_back(Skid {
                            from,
                            to,
                            born: tick,
                        });
                    }
                }
            }
            let chance = if self.reduced { 0.06 } else { 0.22 };
            for wheel in wheels {
                if self.rng.chance(chance) {
                    let drift = car.vel * 0.35;
                    let pos = ground(wheel, 0.3);
                    let (east, rise, north) = (
                        self.rng.range(-0.6, 0.6),
                        self.rng.range(0.3, 0.9),
                        self.rng.range(-0.6, 0.6),
                    );
                    let vel = flat(drift + Vec2::new(east, north)) + Vec3::Y.scale(rise);
                    // About 1.2 to 2 seconds.
                    let life = 70 + self.rng.below(50);
                    self.spawn(Particle {
                        kind: Kind::Smoke,
                        pos,
                        prev: pos,
                        vel,
                        age: 0,
                        life,
                        color: Rgb::new(214, 214, 218),
                    });
                }
            }
            sliding.push((car.id, wheels));
        }
        // Cars are visited in id order, so `sliding` stays sorted.
        self.wheels = sliding;
    }

    /// Every particle drawn `alpha` of the way from its last position to its current one,
    /// coloured for `look`: sparks as short streaks along their flight (a trail), the rest as
    /// sprites, into `sprites` and `streaks`; each flash also lights the scene around it, into
    /// `lights`. `pixel` is how many of the view's pixels make one half-block pixel's height
    /// (`1` at two pixels per cell), so sparks and flashes keep their least size on screen
    /// at any density.
    pub fn draw(&self, alpha: f64, look: &Look, pixel: f64, out: &mut ParticleDraws<'_>) {
        let shade = look.ambient.mul_add(1.6, 0.3).min(1.0);
        for particle in &self.particles {
            let pos = particle.prev.lerp(particle.pos, alpha);
            let t = f64::from(particle.age) / f64::from(particle.life.max(1));
            match particle.kind {
                Kind::Spark => {
                    let color = if t < 0.4 {
                        mix(particle.color, Rgb::new(255, 160, 50), t / 0.4)
                    } else {
                        mix(
                            Rgb::new(255, 160, 50),
                            Rgb::new(190, 40, 20),
                            (t - 0.4) / 0.6,
                        )
                    };
                    // A trail of how far it flies in a fortieth of a second, fading to a dull
                    // red: a streak along its motion on the screen, at least a pixel and a
                    // half wide, so a spark reads from across a junction.
                    let tail = pos - particle.vel.scale(SPARK_TRAIL);
                    out.streaks.push(
                        Streak::new(tail, pos, 0.07, color)
                            .tail(mix(color, Rgb::new(120, 24, 10), 0.6))
                            .at_least(1.5 * pixel),
                    );
                }
                Kind::Smoke => {
                    // Round puffs that grow, then thin out (a screen door) as they fade.
                    let base = mix(particle.color, look.horizon, t.mul_add(0.5, 0.3));
                    let color = mix(Rgb::new(0, 0, 0), base, shade);
                    let coverage = if t < 0.5 {
                        0.9
                    } else {
                        ((1.0 - t) / 0.5).mul_add(0.7, 0.1)
                    };
                    out.sprites.push(
                        Sprite::new(pos, t.mul_add(0.6, 0.3), color)
                            .coverage(coverage)
                            .round(true),
                    );
                }
                Kind::Flash => {
                    // A white-hot core in a thinner halo, both at least a few pixels across,
                    // and a short burst of light on what is around.
                    let fade = 1.0 - t;
                    out.sprites.push(
                        Sprite::new(pos, fade.mul_add(1.8, 0.8), Rgb::new(255, 214, 120))
                            .coverage(0.5)
                            .round(true)
                            .at_least(7.0 * pixel),
                    );
                    out.sprites.push(
                        Sprite::new(pos, fade.mul_add(1.0, 0.5), Rgb::new(255, 252, 236))
                            .round(true)
                            .at_least(4.0 * pixel),
                    );
                    out.lights.push(
                        PointLight::new(pos, Rgb::new(255, 226, 170), 7.5)
                            .intensity(fade * 1.1)
                            .bands(5),
                    );
                }
                Kind::Debris => {
                    let color = mix(Rgb::new(0, 0, 0), particle.color, shade);
                    out.sprites
                        .push(Sprite::new(pos, 0.2, color).at_least(1.0 * pixel));
                }
            }
        }
    }
}

/// Where [`Effects::draw`] puts what it draws.
pub struct ParticleDraws<'a> {
    /// Sprites: smoke, flashes, debris.
    pub sprites: &'a mut Vec<Sprite>,
    /// Streaks: sparks.
    pub streaks: &'a mut Vec<Streak>,
    /// Point lights: flashes.
    pub lights: &'a mut Vec<PointLight>,
}

/// How long a spark's trail is, in seconds of its flight.
const SPARK_TRAIL: f64 = 0.025;

/// One step of a particle's flight.
fn move_particle(particle: &mut Particle) {
    particle.prev = particle.pos;
    particle.age += 1;
    match particle.kind {
        Kind::Spark | Kind::Debris => {
            particle.vel.y = GRAVITY.mul_add(-DT, particle.vel.y);
            let drag = if particle.kind == Kind::Spark {
                0.985
            } else {
                0.995
            };
            particle.vel = particle.vel.scale(drag);
            particle.pos = particle.pos.add_scaled(particle.vel, DT);
            let floor = 0.04;
            if particle.pos.y < floor {
                particle.pos.y = floor;
                let (bounce, friction) = if particle.kind == Kind::Spark {
                    (0.35, 0.6)
                } else {
                    (0.2, 0.4)
                };
                particle.vel = Vec3::new(
                    particle.vel.x * friction,
                    -particle.vel.y * bounce,
                    particle.vel.z * friction,
                );
                if particle.vel.y < 0.3 {
                    particle.vel.y = 0.0;
                }
            }
        }
        Kind::Flash => {}
        Kind::Smoke => {
            particle.vel = particle.vel.scale(0.96);
            particle.vel.y = 0.5f64.mul_add(DT, particle.vel.y);
            particle.pos = particle.pos.add_scaled(particle.vel, DT);
        }
    }
}
