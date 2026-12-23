//! What `resolve.wgsl` is told about a scene: its lights, its fog and its finish.

use bmux_tui_components::raster3d::{Background, Finish, Fog, PointLight, SceneList, View};

use crate::projection::Projection;
use crate::words::{packed, word};

const GRADIENT: u32 = 1;
const STARS: u32 = 2;
const LINES: u32 = 4;
const GRADE: u32 = 8;

const LIGHT_WORDS: usize = 20;

/// A scene's settings, lights and tables.
#[derive(Debug, Default)]
pub struct Resolve {
    pub settings: Vec<u32>,
    pub lights: Vec<u32>,
    pub tables: Vec<u32>,
}

/// Whether `scene`'s own colours need more than drawing.
pub fn scene_needs_pass(scene: &SceneList) -> bool {
    scene.view().is_some() && (!scene.lights().is_empty() || scene.environment().fog != Fog::None)
}

/// Whether `scene` looks different finished.
pub fn has_finish(finish: &Finish) -> bool {
    finish.background != Background::Sky
        || finish.grade.is_some()
        || finish
            .speed_lines
            .is_some_and(|lines| lines.strength > 0.0)
}

fn color(color: bmux_color::Rgb) -> [f64; 3] {
    [color.r, color.g, color.b].map(f64::from)
}

impl Resolve {
    /// Take the lights that may reach something in `view`; how many there are.
    pub fn light(&mut self, view: &View, lights: &[PointLight]) -> u32 {
        self.lights.clear();
        for light in lights {
            self.lights.extend(prepared(view, light).into_iter().flatten());
        }
        u32::try_from(self.lights.len() / LIGHT_WORDS).unwrap_or(u32::MAX)
    }

    /// Settings for `scene`, `samples` to a pixel, with `lights` lights; with its fog if
    /// `fogged` and its finish if `finished`.
    pub fn settle(
        &mut self,
        scene: &SceneList,
        projection: Option<&Projection<'_>>,
        samples: [u16; 2],
        lights: u32,
        finished: bool,
        fogged: bool,
    ) {
        let (pixels, finish) = (scene.pixels(), scene.finish());
        let environment = scene.environment();
        let samples_f = samples.map(f64::from);
        let mut flags = 0;
        self.tables.clear();
        let (mut stars, mut star_block, mut star_shift, mut star_rows) =
            ([0.0; 4], [1; 2], [0; 2], 0);
        if let (true, Background::Gradient(gradient)) = (finished, &finish.background) {
            flags |= GRADIENT;
            self.tables.extend((0..pixels.height).map(|row| {
                let sky = gradient.row(row);
                packed([sky.r, sky.g, sky.b, 255])
            }));
            if let Some(pattern) = gradient.stars.filter(|stars| stars.amount > 0.0) {
                flags |= STARS;
                let [r, g, b] = color(pattern.color);
                stars = [r, g, b, pattern.amount];
                star_block = pattern.size.map(|side| u32::from(side.max(1)));
                let shift = pattern.shift.to_le_bytes();
                star_shift = [
                    u32::from_le_bytes([shift[0], shift[1], shift[2], shift[3]]),
                    u32::from_le_bytes([shift[4], shift[5], shift[6], shift[7]]),
                ];
                // The rows above three blocks from the horizon.
                let rows = f64::from(star_block[1]).mul_add(-3.0, gradient.horizon_row);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Saturates.
                {
                    star_rows = rows.ceil() as u32;
                }
            }
        } else {
            self.tables.resize(usize::from(pixels.height), 0);
        }
        let lines = finish
            .speed_lines
            .filter(|lines| finished && lines.strength > 0.0);
        let (mut line_color, mut strength, mut phase) = ([0.0; 3], 0.0, 0.0);
        if let Some(lines) = lines {
            flags |= LINES;
            line_color = color(lines.color);
            strength = lines.strength;
            phase = (lines.phase * 2.0).rem_euclid(1.0);
        }
        if let Some(grade) = finish.grade.as_ref().filter(|_| finished) {
            flags |= GRADE;
            let [red, green, blue] = grade.tables();
            self.tables.extend(
                red.iter()
                    .zip(green)
                    .zip(blue)
                    .map(|((red, green), blue)| packed([*red, *green, *blue, 255])),
            );
        }
        let (fog_kind, fog) = fog(if fogged { environment.fog } else { Fog::None });
        let depth = projection.map(Projection::depth_scale).unwrap_or_default();
        let rays = scene.view().map_or([0.0; 4], |view| {
            let lens = view.lens();
            let (fx, fy) = (lens.fx * samples_f[0], lens.fy * samples_f[1]);
            [1.0 / fx, -lens.cx / lens.fx, -1.0 / fy, lens.cy / lens.fy]
        });
        let ambient = if environment.ambient.is_finite() {
            environment.ambient.max(0.05)
        } else {
            1.0
        };
        let [sky_r, sky_g, sky_b] = color(environment.sky);
        self.settings.clear();
        self.settings.extend([
            u32::from(pixels.width) * u32::from(samples[0]),
            u32::from(pixels.height) * u32::from(samples[1]),
            lights,
            flags,
        ]);
        self.settings.extend(rays.map(word));
        self.settings.extend([
            word(depth.scale),
            word(depth.offset),
            word(1.0 / ambient),
            fog_kind,
        ]);
        self.settings.extend(fog.map(word));
        self.settings.extend(samples_f.map(word));
        self.settings.extend([
            word(f64::from(pixels.width)),
            word(f64::from(pixels.height)),
            word(strength),
            word(phase),
        ]);
        self.settings.extend([sky_r, sky_g, sky_b, 255.0].map(word));
        self.settings
            .extend([line_color[0], line_color[1], line_color[2], 0.0].map(word));
        self.settings.extend(stars.map(word));
        self.settings.extend(star_block);
        self.settings.extend(star_shift);
        self.settings.extend([star_rows, 0, 0, 0]);
    }
}

/// A fog's kind and parameters, as the shader takes them.
fn fog(fog: Fog) -> (u32, [f64; 2]) {
    const NONE: (u32, [f64; 2]) = (0, [0.0; 2]);
    match fog {
        Fog::None => NONE,
        Fog::Linear { start, end } if !(start.is_finite() && end.is_finite()) => NONE,
        Fog::Linear { start, end } if end > start => (1, [start, 1.0 / (end - start)]),
        Fog::Linear { start, .. } => (2, [start, 0.0]),
        Fog::Exponential { density } if density.is_finite() && density > 0.0 => (3, [density, 0.0]),
        Fog::Exponential { .. } => NONE,
    }
}

/// `light` in camera space with a sphere around what it can light; `None` when it lights
/// nothing.
fn prepared(view: &View, light: &PointLight) -> Option<[u32; LIGHT_WORDS]> {
    let radius = light.radius;
    let shines = radius.is_finite()
        && radius > 0.0
        && light.intensity.is_finite()
        && light.intensity > 0.0;
    if !shines || !view.sphere_visible(light.position, radius) {
        return None;
    }
    let center = view.to_camera(light.position);
    let cone = light.spot.and_then(|spot| {
        let tip = view.to_camera(light.position + spot.direction);
        let axis = bmux_tui_components::world::Vec3::new(
            tip[0] - center[0],
            tip[1] - center[1],
            tip[2] - center[2],
        )
        .normalized()?;
        Some(([axis.x, axis.y, axis.z], spot.inner, spot.outer))
    });
    // With bands, a strength below half of one rounds to nothing.
    let lit = if light.bands > 0 {
        let least = (0.5 / f64::from(light.bands)).sqrt();
        radius * (1.0 - least).max(0.0).sqrt()
    } else {
        radius
    };
    // More than the rounding of the shader's arithmetic.
    let pad = radius * 1e-3;
    let mut bound = (center, lit + pad);
    if let Some((axis, inner, outer)) = cone {
        // A cone of half-angle `a` (at most 60 degrees) lies within the sphere of radius
        // `r / (2 cos a)` that far along its axis.
        let cosine = inner.min(outer);
        if cosine.is_finite() && cosine >= 0.5 {
            let half = lit / (2.0 * cosine);
            bound = (
                std::array::from_fn(|k| axis[k].mul_add(half, center[k])),
                half + pad,
            );
        }
    }
    let (axis, inner, outer) = cone.unwrap_or(([0.0; 3], 0.0, 0.0));
    let scale = color(light.color).map(|channel| light.intensity * channel / 255.0);
    Some([
        word(center[0]),
        word(center[1]),
        word(center[2]),
        word(1.0 / (radius * radius)),
        word(axis[0]),
        word(axis[1]),
        word(axis[2]),
        word(inner),
        word(scale[0]),
        word(scale[1]),
        word(scale[2]),
        word(outer),
        word(bound.0[0]),
        word(bound.0[1]),
        word(bound.0[2]),
        word(bound.1),
        word(f64::from(light.bands)),
        u32::from(cone.is_some()),
        0,
        0,
    ])
}
