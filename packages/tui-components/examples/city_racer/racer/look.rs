//! How the city looks: the time of day (day, dusk, night, rain, or a cycle through them),
//! which sets the sky, the light, the fog and what glows, and the accessibility settings (a
//! high-contrast palette and reduced motion).
//!
//! A look is a pure function of the setting and the simulation tick, so a replayed game looks
//! the same frame for frame.

use bmux_color::Rgb;
use bmux_tui_components::raster3d::{DirectionalLight, Environment, Fog};
use bmux_tui_components::world::Vec3;

/// The time of day (and weather) the city is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeOfDay {
    /// A clear day.
    #[default]
    Day,
    /// Low sun, long orange light, lights coming on.
    Dusk,
    /// Dark: lit windows, street lamps, headlights.
    Night,
    /// Overcast with rain and thick fog.
    Rain,
    /// Day, dusk, night and dawn in turn, a full day every [`CYCLE_TICKS`].
    Cycle,
}

/// A whole day of the cycle, in simulation ticks (four minutes).
pub const CYCLE_TICKS: u64 = 4 * 60 * 60;

impl TimeOfDay {
    /// Every setting, in the order the key and the menu step through them.
    pub const ALL: [Self; 5] = [Self::Day, Self::Dusk, Self::Night, Self::Rain, Self::Cycle];

    /// The next setting.
    #[must_use]
    pub fn next(self) -> Self {
        self.step(1)
    }

    /// The setting `step` places along [`Self::ALL`] (wrapping).
    #[must_use]
    pub fn step(self, step: i32) -> Self {
        let index = Self::ALL.iter().position(|time| *time == self).unwrap_or(0);
        let len = Self::ALL.len();
        let offset = i32::try_from(len)
            .ok()
            .and_then(|count| usize::try_from(step.rem_euclid(count)).ok())
            .unwrap_or(0);
        Self::ALL[(index + offset) % len]
    }

    /// Its name in menus and flags.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Dusk => "dusk",
            Self::Night => "night",
            Self::Rain => "rain",
            Self::Cycle => "cycle",
        }
    }

    /// The setting named `name` (as [`Self::label`] names it).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|time| time.label() == name)
    }
}

/// Everything the time of day decides about a frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    /// The sky at the horizon, and the fog's colour.
    pub horizon: Rgb,
    /// The sky overhead.
    pub zenith: Rgb,
    /// The sun's (or moon's) direction of travel.
    pub light_direction: Vec3,
    /// Its colour.
    pub light_color: Rgb,
    /// The ambient light.
    pub ambient: f64,
    /// The fog.
    pub fog: Fog,
    /// How far anything is drawn (m): where the fog has made everything sky.
    pub view_distance: f64,
    /// How brightly lit windows glow, 0 (off) to 1.
    pub windows: f64,
    /// How brightly street lamps shine, 0 (off) to 1.
    pub lamps: f64,
    /// How brightly headlights shine, 0 (off) to 1.
    pub headlights: f64,
    /// How hard it rains, 0 to 1.
    pub rain: f64,
    /// How many stars show, 0 to 1.
    pub stars: f64,
}

/// A clear day: the look R4 shipped with.
pub const DAY: Look = Look {
    horizon: Rgb::new(190, 205, 222),
    zenith: Rgb::new(84, 128, 192),
    light_direction: Vec3::new(-0.42, -0.82, -0.38),
    light_color: Rgb::new(255, 250, 240),
    ambient: 0.42,
    fog: Fog::Linear {
        start: 70.0,
        end: 230.0,
    },
    view_distance: 230.0,
    windows: 0.0,
    lamps: 0.0,
    headlights: 0.0,
    rain: 0.0,
    stars: 0.0,
};

/// Dusk: a low sun in the west, an orange horizon under a violet sky.
pub const DUSK: Look = Look {
    horizon: Rgb::new(236, 150, 104),
    zenith: Rgb::new(64, 58, 118),
    light_direction: Vec3::new(0.92, -0.26, -0.28),
    light_color: Rgb::new(255, 176, 112),
    ambient: 0.3,
    fog: Fog::Linear {
        start: 60.0,
        end: 220.0,
    },
    view_distance: 220.0,
    windows: 0.55,
    lamps: 0.6,
    headlights: 0.6,
    rain: 0.0,
    stars: 0.0,
};

/// Night: a dark blue sky, a faint moon, the city's own lights.
pub const NIGHT: Look = Look {
    horizon: Rgb::new(26, 30, 52),
    zenith: Rgb::new(6, 8, 22),
    light_direction: Vec3::new(-0.3, -0.8, 0.52),
    light_color: Rgb::new(120, 140, 196),
    ambient: 0.16,
    fog: Fog::Linear {
        start: 50.0,
        end: 200.0,
    },
    view_distance: 200.0,
    windows: 1.0,
    lamps: 1.0,
    headlights: 1.0,
    rain: 0.0,
    stars: 1.0,
};

/// Rain: a low grey sky, thick fog, lamps and headlights on.
pub const RAIN: Look = Look {
    horizon: Rgb::new(118, 126, 136),
    zenith: Rgb::new(74, 80, 92),
    light_direction: Vec3::new(-0.2, -0.95, -0.2),
    light_color: Rgb::new(196, 202, 214),
    ambient: 0.5,
    fog: Fog::Exponential { density: 0.014 },
    view_distance: 220.0,
    windows: 0.3,
    lamps: 0.45,
    headlights: 0.7,
    rain: 1.0,
    stars: 0.0,
};

/// The look of `time` at simulation `tick` (only a cycle depends on the tick).
#[must_use]
pub fn look(time: TimeOfDay, tick: u64) -> Look {
    match time {
        TimeOfDay::Day => DAY,
        TimeOfDay::Dusk => DUSK,
        TimeOfDay::Night => NIGHT,
        TimeOfDay::Rain => RAIN,
        TimeOfDay::Cycle => cycle(tick),
    }
}

/// The cycle at `tick`: a long day, dusk, a long night, dawn (dusk again), and back.
fn cycle(tick: u64) -> Look {
    // Ticks below a day: exact in a double.
    #[allow(clippy::cast_precision_loss)]
    let phase = (tick % CYCLE_TICKS) as f64 / CYCLE_TICKS as f64;
    let keys: [(f64, Look); 7] = [
        (0.0, DAY),
        (0.3, DAY),
        (0.4, DUSK),
        (0.5, NIGHT),
        (0.8, NIGHT),
        (0.9, DUSK),
        (1.0, DAY),
    ];
    for pair in keys.windows(2) {
        let ((t0, a), (t1, b)) = (pair[0], pair[1]);
        if phase <= t1 {
            let t = if t1 > t0 {
                (phase - t0) / (t1 - t0)
            } else {
                0.0
            };
            return blend(&a, &b, smooth(t));
        }
    }
    DAY
}

fn smooth(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * 2.0f64.mul_add(-t, 3.0)
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    (b - a).mul_add(t, a)
}

/// `a` moved `t` of the way to `b`, per channel.
#[must_use]
pub fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let channel = |a: u8, b: u8| to_channel(lerp(f64::from(a), f64::from(b), t));
    Rgb::new(channel(a.r, b.r), channel(a.g, b.g), channel(a.b, b.b))
}

// A colour channel rounded and clamped to 0..=255: the cast cannot truncate.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
const fn to_channel(value: f64) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

/// Two looks blended (both with linear fog, as every look in the cycle has).
fn blend(a: &Look, b: &Look, t: f64) -> Look {
    let fog = match (a.fog, b.fog) {
        (Fog::Linear { start: s0, end: e0 }, Fog::Linear { start: s1, end: e1 }) => Fog::Linear {
            start: lerp(s0, s1, t),
            end: lerp(e0, e1, t),
        },
        _ if t < 0.5 => a.fog,
        _ => b.fog,
    };
    let direction = a
        .light_direction
        .lerp(b.light_direction, t)
        .normalized()
        .unwrap_or(a.light_direction);
    Look {
        horizon: mix(a.horizon, b.horizon, t),
        zenith: mix(a.zenith, b.zenith, t),
        light_direction: direction,
        light_color: mix(a.light_color, b.light_color, t),
        ambient: lerp(a.ambient, b.ambient, t),
        fog,
        view_distance: lerp(a.view_distance, b.view_distance, t),
        windows: lerp(a.windows, b.windows, t),
        lamps: lerp(a.lamps, b.lamps, t),
        headlights: lerp(a.headlights, b.headlights, t),
        rain: lerp(a.rain, b.rain, t),
        stars: lerp(a.stars, b.stars, t),
    }
}

impl Look {
    /// The rasterizer's environment: the horizon as sky and fog colour, the light, the fog.
    #[must_use]
    pub const fn environment(&self) -> Environment {
        Environment {
            sky: self.horizon,
            light: DirectionalLight {
                direction: self.light_direction,
                color: self.light_color,
            },
            ambient: self.ambient,
            fog: self.fog,
        }
    }

    /// Whether the city's lights are on at all.
    #[must_use]
    pub fn lights_on(&self) -> bool {
        self.lamps > 0.02 || self.windows > 0.02 || self.headlights > 0.02
    }
}

/// The accessibility settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Access {
    /// A high-contrast palette: a stronger scene, plain black and white panels, and cars told
    /// apart by brightness as well as hue.
    pub high_contrast: bool,
    /// No camera shake, no widening field of view, no speed lines, fewer particles.
    pub reduced_motion: bool,
}

/// `color` with its contrast raised around mid grey (the high-contrast palette's scene).
#[must_use]
pub fn high_contrast(color: Rgb) -> Rgb {
    let channel = |value: u8| to_channel((f64::from(value) - 118.0).mul_add(1.45, 128.0));
    Rgb::new(channel(color.r), channel(color.g), channel(color.b))
}
