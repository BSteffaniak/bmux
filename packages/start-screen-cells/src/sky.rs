//! What is behind the sessions, and the colours that go with it.

use crate::canvas::Ink;

/// The scenes of a terminal, in the order one switches through them.
pub const NAMES: [&str; 3] = ["living-light", "deep-space", "retro-glass"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sky {
    /// Aurora over still water.
    LivingLight,
    /// Stars that pass as one moves through the sessions.
    DeepSpace,
    /// An amber monitor.
    RetroGlass,
}

/// The colours of the words and lines of a scene.
#[derive(Clone, Copy)]
pub struct Colors {
    pub bright: Ink,
    pub quiet: Ink,
    pub accent: Ink,
    pub other: Ink,
    /// What a session stands on.
    pub ground: Ink,
}

impl Sky {
    pub const fn number(scene: usize) -> Self {
        match scene % NAMES.len() {
            0 => Self::LivingLight,
            1 => Self::DeepSpace,
            _ => Self::RetroGlass,
        }
    }

    pub const fn colors(self) -> Colors {
        match self {
            Self::LivingLight => Colors {
                bright: Ink::of(0x00f2_f7ff),
                quiet: Ink::of(0x0092_a6bd),
                accent: Ink::of(0x0059_e3b8),
                other: Ink::of(0x008f_7bff),
                ground: Ink::of(0x0008_1019),
            },
            Self::DeepSpace => Colors {
                bright: Ink::of(0x00ff_f5ea),
                quiet: Ink::of(0x00a3_9bb8),
                accent: Ink::of(0x00ff_a86b),
                other: Ink::of(0x007a_86ff),
                ground: Ink::of(0x000b_0915),
            },
            Self::RetroGlass => Colors {
                bright: Ink::of(0x00ff_cf7a),
                quiet: Ink::of(0x00b0_7424),
                accent: Ink::of(0x00ff_b13d),
                other: Ink::of(0x00d6_7a1c),
                ground: Ink::of(0x0012_0a02),
            },
        }
    }

    /// The colour at a half cell of a sky `columns` wide and `halves` high, `time` seconds after
    /// it was shown, `along` that many sessions.
    #[allow(clippy::cast_precision_loss)] // cells
    pub fn at(self, x: i32, y: i32, [columns, halves]: [i32; 2], time: f32, along: f32) -> Ink {
        let (across, down) = (x as f32 / columns as f32, y as f32 / halves as f32);
        match self {
            Self::LivingLight => living_light(across, down, time, along),
            Self::DeepSpace => deep_space(across, down, time, along),
            Self::RetroGlass => retro_glass(y, across, down, time),
        }
    }
}

impl Sky {
    /// The star at a cell of a sky `rows` high, if there is one, and how bright it is.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)] // cells
    pub fn star(
        self,
        x: i32,
        y: i32,
        rows: i32,
        time: f32,
        along: f32,
    ) -> Option<(&'static str, f32)> {
        let bright = match self {
            Self::LivingLight => {
                star(x, y, time, 0.982) * (1.0 - y as f32 / (rows as f32 * HORIZON)).max(0.0)
            }
            // Near ones pass faster.
            Self::DeepSpace => [(1.5, 0.986, 0.45), (4.0, 0.992, 0.75), (9.0, 0.997, 1.1)]
                .into_iter()
                .map(|(speed, rare, bright)| {
                    let moved = x + (along * speed).round() as i32;
                    star(moved, y + 1000 * speed as i32, time, rare) * bright
                })
                .fold(0.0, f32::max),
            Self::RetroGlass => 0.0,
        };
        let look = if bright > 0.7 { "✦" } else { "·" };
        (bright > 0.05).then_some((look, bright.min(1.0)))
    }
}

/// Where the water begins.
pub const HORIZON: f32 = 0.7;

fn wave(angle: f32) -> f32 {
    libm::sinf(angle)
}

/// A steady value from 0 to 1 for a place.
#[allow(clippy::cast_precision_loss, clippy::cast_sign_loss)] // only for its scatter
fn chance(x: i32, y: i32) -> f32 {
    let mut mixed = (x as u32).wrapping_mul(0x9e37_79b1) ^ (y as u32).wrapping_mul(0x85eb_ca6b);
    mixed ^= mixed >> 15;
    mixed = mixed.wrapping_mul(0x2c1b_3c6d);
    mixed ^= mixed >> 13;
    (mixed & 0xffff) as f32 / 65535.0
}

/// How bright a star at a cell is, for one of so `rare`; most cells have none.
fn star(x: i32, y: i32, time: f32, rare: f32) -> f32 {
    let seed = chance(x, y);
    if seed < rare {
        return 0.0;
    }
    let own = chance(y, x);
    let twinkle = 0.25 * libm::sinf(time.mul_add(1.0 + own, own * 40.0));
    twinkle.mul_add(own, own.mul_add(0.7, 0.2))
}

fn aurora(across: f32, down: f32, time: f32) -> Ink {
    let mut light = Ink::default();
    let curtains = [
        (0.30, 3.1, 0.11, 0.0, Ink::of(0x0025_d79b)),
        (0.22, 4.7, -0.08, 2.1, Ink::of(0x002a_9be8)),
        (0.38, 2.3, 0.06, 4.4, Ink::of(0x0084_52f0)),
    ];
    for (base, bends, speed, phase, ink) in curtains {
        let bend = wave(across.mul_add(bends * 2.0, time * speed * 2.0 + phase));
        let fine = wave(across.mul_add(bends * 5.3, phase - time * speed * 3.0));
        let edge = 0.035_f32.mul_add(fine, 0.1_f32.mul_add(bend, base));
        let above = edge - down;
        // A sharp lower edge, and rays that fade upwards.
        let shape = if above < 0.0 {
            libm::expf(above * 38.0)
        } else {
            libm::expf(-above * 6.5)
        };
        let folds = 0.25_f32.mul_add(
            wave(across.mul_add(41.0, time.mul_add(0.35, phase * 3.0) + 2.0 * bend)),
            0.75,
        );
        let strength = 0.3_f32.mul_add(wave(time.mul_add(0.19, phase + across * 2.0)), 0.7);
        light = light.lit(ink, 0.62 * shape * folds * strength);
    }
    light
}

fn living_light(across: f32, down: f32, time: f32, along: f32) -> Ink {
    let across = across + 0.03 * along;
    let air = |down: f32| Ink::of(0x0004_0814).to(Ink::of(0x000d_2233), down / HORIZON);
    if down < HORIZON {
        return air(down).lit(aurora(across, down, time), 1.0);
    }
    let depth = (down - HORIZON) / (1.0 - HORIZON);
    let ripple = 0.012 * depth * wave(down.mul_add(150.0, time * 1.1))
        + 0.006 * wave(across.mul_add(37.0, down.mul_add(60.0, -time)));
    // What is above is seen in the water, longer and darker.
    let above = depth.mul_add(-0.62, HORIZON);
    let mirrored = air(above).lit(aurora(across + ripple, above, time), 0.62 - 0.35 * depth);
    let shore = libm::expf(-depth * 22.0) * 0.10;
    mirrored
        .to(Ink::of(0x0002_050b), 0.25 + 0.45 * depth)
        .lit(Ink::of(0x0059_e3b8), shore)
}

fn deep_space(across: f32, down: f32, time: f32, along: f32) -> Ink {
    let mut ink = Ink::of(0x0004_030b).to(Ink::of(0x000a_0818), down);
    let cloud = |scale: f32, phase: f32| {
        let bend = wave(across.mul_add(scale, 0.12_f32.mul_add(along, phase + time * 0.02)));
        let other = wave(down.mul_add(scale * 1.7, bend.mul_add(1.3, phase * 2.0)));
        (0.5 * bend * other + 0.5).clamp(0.0, 1.0)
    };
    let mist = libm::powf(cloud(4.2, 0.4) * cloud(7.1, 2.6), 1.4);
    let warm = libm::powf(cloud(3.1, 4.0) * cloud(6.3, 1.1), 1.9);
    ink = ink
        .lit(Ink::of(0x003a_2f9e), mist * 0.7)
        .lit(Ink::of(0x00c2_4a3a), warm * 0.45);
    ink
}

fn retro_glass(y: i32, across: f32, down: f32, time: f32) -> Ink {
    let (dx, dy) = (across - 0.5, down - 0.5);
    let middle = 1.0 - libm::hypotf(dx, dy) * 1.25;
    // The beam comes by every few seconds.
    let beam = down - libm::fmodf(time * 0.16, 1.4);
    let beam = if beam < 0.0 {
        libm::expf(beam * 9.0)
    } else {
        0.0
    };
    let line = if y % 2 == 0 { 1.0 } else { 0.72 };
    Ink::of(0x0005_0300)
        .lit(Ink::of(0x0040_2606), middle.max(0.0) * line)
        .lit(Ink::of(0x0050_300a), beam * 0.35 * line)
}
