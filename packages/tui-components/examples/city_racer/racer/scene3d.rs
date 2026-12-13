//! The city in 3D: meshes built once from the game's `City` (roads with markings, kerbs,
//! buildings with window bands, parks, trees, lamps, barriers, signals), car meshes per body
//! and paint, and the frame drawn through `raster3d` into a reused buffer.
//!
//! Static geometry is baked per block, building, road and intersection, and trees, lamps and
//! signals are instances of shared meshes; every static item is bucketed once in a
//! `UniformGrid`, and a frame submits only what the grid finds in front of the camera within
//! the fog, nearest first; buildings and roads far enough that their detail would be a few
//! pixels draw simpler meshes. Cars are instances of one body mesh per body size, tinted by
//! their paint, with steered wheels and lights. The sky is a gradient from the horizon (the
//! fog colour) up.
//!
//! The time of day ([`Look`]) sets the light, the fog and the sky. When the city's lights are
//! on, lit windows (a fixed pattern per building, baked into a glowing mesh per building, and
//! for a building drawn from afar a glow of their average), lamp
//! heads and tail lights glow, and street lamps and headlights light the scene through
//! `raster3d` point lights. Skid marks are decals on the road, particles are sprites and
//! streaks (sparks, rain), the best lap's ghost is a screen-door (dithered) car, and
//! billboards are world surfaces in the same depth buffer.

use bmux_color::Rgb;
use bmux_tui::geometry::Size;
use bmux_tui::image::ImagePayload;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::Style;
use bmux_tui_components::raster3d::{
    ColorHold, Environment, Fog, FrameBuffer, Instance, Material, Mesh, PaintOptions, PointLight,
    RasterStats, Rasterizer, Shading, Sprite, Streak, SurfaceRaster, SurfaceStyle, TextMode,
    Texture, TextureMaterial, TexturedQuad, Transform, UniformGrid, View,
};
use bmux_tui_components::world::{Camera, Vec3, World, WorldLayout};

use super::boards::{BOARD_BASE, Site, board_size};
use super::camera::{Pose, flat, ground, heading_yaw, yaw_toward};
use super::effects::{Effects, ParticleDraws, SKID_LIFE};
use super::look::{Access, DAY, Look, high_contrast};
use crate::game::car::{CarId, Role};
use crate::game::city::{Building, City, Dir, ObstacleKind, Route, Signal};
use crate::game::math::Vec2;
use crate::game::rng::mix as hash;

/// Cars farther than this (m) are drawn without wheels and lights (at two pixels per cell; a
/// denser view moves this and [`CAR_BOX_DISTANCE`] out as it does [`far_distance`]).
const CAR_DETAIL_DISTANCE: f64 = 80.0;
/// Cars farther than this (m) are drawn as one box of their size and paint.
const CAR_BOX_DISTANCE: f64 = 130.0;
/// Static items whose centre is where the fog hides at least this share of the colour (in the
/// day's fog, 134 m) may draw their far mesh: buildings as plain boxes in the blend of their
/// wall and window colours, roads without markings. A denser view moves the threshold out to
/// where a storey is [`FAR_STOREY_PIXELS`] tall (see [`far_distance`]).
const FAR_SHARE: f64 = 0.4;
/// The lowest storey a building has (m).
const STOREY: f64 = 3.1;
/// How many pixels tall a storey may be at most where its window bands are left out.
const FAR_STOREY_PIXELS: f64 = 3.0;
/// Bucket size of the static grid (m).
const GRID_CELL: f64 = 24.0;
/// Street lamps light the scene within this distance of the camera (m).
const LAMP_LIGHT_DISTANCE: f64 = 120.0;
/// The most street lamps lighting a frame (the nearest).
const LAMP_LIGHTS: usize = 28;
/// Cars' headlights light the scene within this distance of the camera (m).
const HEADLIGHT_DISTANCE: f64 = 70.0;
/// The most cars whose headlights light a frame (the nearest; the player's always).
const HEADLIGHTS: usize = 3;
/// Skid marks farther than this are not drawn (m).
const SKID_DISTANCE: f64 = 110.0;
/// The levels a light's falloff is rounded to: rings of light, which a terminal sends far more
/// cheaply than a smooth falloff (every cell of which differs from its neighbours).
const LIGHT_BANDS: u32 = 5;
/// Nearer than this (m), tail lights show as their lamps alone; farther, as glowing dots.
const TAIL_GLOW_DISTANCE: f64 = 14.0;
/// The tag of skid-mark decals (below `SurfaceRaster`'s range).
const SKID_TAG: u32 = 1;

const ASPHALT: Rgb = Rgb::new(62, 64, 70);
const JUNCTION: Rgb = Rgb::new(66, 67, 73);
const MARKING: Rgb = Rgb::new(222, 222, 214);
const CENTRE_LINE: Rgb = Rgb::new(220, 182, 64);
const KERB_TOP: Rgb = Rgb::new(156, 154, 148);
const KERB_SIDE: Rgb = Rgb::new(120, 118, 112);
const GRASS: Rgb = Rgb::new(76, 112, 60);
const PARK: Rgb = Rgb::new(88, 132, 66);
const PLAZA: Rgb = Rgb::new(132, 128, 120);
const DARK: Rgb = Rgb::new(34, 34, 38);
const SKID: Rgb = Rgb::new(22, 22, 24);

/// One car to draw this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CarDraw {
    /// Identity.
    pub id: CarId,
    /// Who drives it.
    pub role: Role,
    /// Paint choice.
    pub paint: u32,
    /// Interpolated position and heading.
    pub pose: Pose,
    /// Length, width, height (m).
    pub size: [f64; 3],
    /// Front wheel angle (rad).
    pub wheel_angle: f64,
    /// Brake lights on.
    pub braking: bool,
    /// Damage, 0 to 1.
    pub damage: f64,
}

/// What a frame draws besides the city and the cars.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Extras {
    /// The race's next gate (its index in the route).
    pub next_gate: Option<usize>,
    /// The best lap's ghost.
    pub ghost: Option<Pose>,
}

/// Everything one frame of the scene is drawn from.
#[derive(Clone, Copy)]
pub struct FrameInput<'a> {
    /// The city.
    pub city: &'a City,
    /// The simulation tick (signals, rain).
    pub tick: u64,
    /// How far between the last two steps the frame is drawn.
    pub alpha: f64,
    /// The viewport.
    pub cells: Size,
    /// The camera.
    pub camera: &'a Camera,
    /// The cars.
    pub cars: &'a [CarDraw],
    /// The gate and the ghost.
    pub extras: Extras,
    /// The time of day.
    pub look: &'a Look,
    /// The accessibility settings.
    pub access: Access,
    /// Particles and skid marks.
    pub effects: Option<&'a Effects>,
    /// Billboards: their world and its layout for this camera and viewport.
    pub boards: Option<(&'a World<'a>, &'a WorldLayout)>,
}

/// A static item of the grid: a mesh (and a simpler one for afar), where it stands, and
/// whether it carries signals.
#[derive(Debug, Clone)]
struct Static {
    mesh: usize,
    far: Option<usize>,
    instance: Instance,
    center: Vec3,
    signals: Option<u32>,
    /// The mesh of its lit windows (a building's), drawn when the city's lights are on.
    glow: Option<usize>,
    /// The glow drawn with its far mesh: each wall's windows as their average light.
    far_glow: Option<usize>,
    /// Where its lamp's head is (a street lamp's), lit when the city's lights are on.
    lamp: Option<Vec3>,
}

/// One car body size and its meshes.
#[derive(Debug, Clone)]
struct CarModel {
    size: [u64; 3],
    body: Mesh,
    /// The body as one box, for afar.
    far: Mesh,
    lights: Mesh,
    brake_lights: Mesh,
    /// The player's roof stripes.
    stripes: Mesh,
    /// A rival's roof beacon.
    beacon: Mesh,
}

/// Counts of the last frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameCounts {
    /// Static items the grid returned.
    pub statics: usize,
    /// Of those, the items drawn with their far mesh.
    pub far: usize,
    /// Cars submitted.
    pub cars: usize,
    /// Point lights applied.
    pub lights: usize,
    /// Sprites (particles, glows) drawn.
    pub sprites: usize,
    /// Streaks (sparks, rain) drawn.
    pub streaks: usize,
    /// Skid marks drawn.
    pub skids: usize,
    /// Billboards drawn.
    pub boards: usize,
    /// The rasterizer's counters.
    pub raster: RasterStats,
}

/// The sky of the last frame.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SkyPaint {
    horizon: Rgb,
    zenith: Rgb,
    stars: f64,
    /// Pixels per radian of turn and the camera's heading, so stars stay put as it turns.
    focal: f64,
    heading: f64,
}

/// The 3D scene: meshes, the grid, and the reused buffers.
pub struct Scene3d {
    meshes: Vec<Mesh>,
    statics: Vec<Static>,
    grid: UniformGrid,
    ground: Mesh,
    signal_pole: Mesh,
    signal_heads: [Mesh; 3],
    lamp_head: Mesh,
    intersections: Vec<(Vec2, Vec<Dir>)>,
    half_road: f64,
    models: Vec<CarModel>,
    wheel: Mesh,
    gates: Vec<Mesh>,
    skid: Texture,
    raster: Rasterizer,
    surfaces: SurfaceRaster,
    frame: FrameBuffer,
    visible: Vec<u32>,
    order: Vec<(f64, u32)>,
    lamps: Vec<(f64, Vec3)>,
    lights: Vec<PointLight>,
    sprites: Vec<Sprite>,
    strokes: Vec<Streak>,
    horizon: f64,
    sky: SkyPaint,
    access: Access,
    /// The time of the last frame (s), for the speed lines.
    time: f64,
    /// How strongly the last paint streaked the view (0 to 1), for the image too.
    streaks: f64,
    counts: FrameCounts,
    /// The same frame at a pixel presenter's density, when one was drawn.
    pixels: PixelFrame,
    /// What each cell showed last, for [`ScenePaint::hold`].
    hold: ColorHold,
}

/// A frame drawn at more than two pixels per cell, shown as an image by a pixel presenter.
#[derive(Debug, Clone, Default)]
struct PixelFrame {
    frame: FrameBuffer,
    horizon: f64,
    sky: Option<SkyPaint>,
    density: [u16; 2],
    counts: FrameCounts,
}

/// How [`Scene3d::paint`] paints the last frame's cells.
#[derive(Clone, Copy)]
pub struct ScenePaint<'a> {
    /// The palette and the quantization.
    pub options: PaintOptions,
    /// Keep a cell's colours while its pixels move less than this per channel (`0`: off; see
    /// [`ColorHold`]).
    pub hold: u8,
    /// How strongly speed lines streak the edges of the view (0 to 1).
    pub speed_lines: f64,
    /// The billboards' layout: their cells seen cell for cell are painted as text.
    pub boards: Option<&'a WorldLayout>,
}

impl Scene3d {
    /// Build the meshes of `city` (the gates of `route`, the gantries of the billboards at
    /// `sites`) and bucket them.
    #[must_use]
    pub fn new(city: &City, route: Option<&Route>, sites: &[Site]) -> Self {
        let (mut meshes, mut statics) = build_statics(city);
        for site in sites {
            let mesh = gantry_mesh(city, site);
            let center = mesh
                .bounding_sphere()
                .map_or(Vec3::ZERO, |(center, _)| center);
            statics.push(Static {
                mesh: meshes.len(),
                far: None,
                instance: Instance::IDENTITY,
                center,
                signals: None,
                glow: None,
                far_glow: None,
                lamp: None,
            });
            meshes.push(mesh);
        }
        let grid = UniformGrid::build(
            GRID_CELL,
            statics.iter().enumerate().map(|(id, item)| {
                let (center, radius) = meshes[item.mesh]
                    .bounding_sphere()
                    .unwrap_or((Vec3::ZERO, 0.0));
                let center = item.instance.transform.apply(center);
                let radius = radius * item.instance.transform.stretch();
                (u32::try_from(id).unwrap_or(u32::MAX), center, radius)
            }),
        );

        let bounds = city.bounds.inflate(600.0);
        let ground_mesh = Mesh::quad(
            [
                Vec2::new(bounds.min.x, bounds.min.z),
                Vec2::new(bounds.max.x, bounds.min.z),
                Vec2::new(bounds.max.x, bounds.max.z),
                Vec2::new(bounds.min.x, bounds.max.z),
            ]
            .map(|corner| ground(corner, -0.03)),
            GRASS,
        );
        let gates = route.map_or_else(Vec::new, |route| {
            route
                .checkpoints
                .iter()
                .enumerate()
                .map(|(index, gate)| gate_mesh(gate.gate(), index == 0))
                .collect()
        });
        // Skid marks fade from dark rubber to the road's colour as they age (one texel per
        // sixteenth of their life, read at the texel's centre).
        let skid = Texture::from_fn(1, 16, |_, v| {
            Some(darken_toward(SKID, ASPHALT, f64::from(v) / 15.0))
        });

        Self {
            meshes,
            statics,
            grid,
            ground: ground_mesh,
            signal_pole: signal_pole_mesh(),
            signal_heads: [
                signal_head_mesh(Signal::Red),
                signal_head_mesh(Signal::Amber),
                signal_head_mesh(Signal::Green),
            ],
            lamp_head: lamp_head_mesh(),
            intersections: city
                .intersections
                .iter()
                .map(|crossing| (crossing.center, crossing.approaches.clone()))
                .collect(),
            half_road: city.road_width * 0.5,
            models: Vec::new(),
            wheel: wheel_mesh(),
            gates,
            skid,
            raster: Rasterizer::new(),
            surfaces: SurfaceRaster::new()
                .with_style(SurfaceStyle::DEFAULT.text(TextMode::Legible { tolerance: 0.35 })),
            frame: FrameBuffer::new(),
            visible: Vec::new(),
            order: Vec::new(),
            lamps: Vec::new(),
            lights: Vec::new(),
            sprites: Vec::new(),
            strokes: Vec::new(),
            horizon: 0.0,
            sky: SkyPaint {
                horizon: DAY.horizon,
                zenith: DAY.zenith,
                stars: 0.0,
                focal: 1.0,
                heading: 0.0,
            },
            access: Access::default(),
            time: 0.0,
            streaks: 0.0,
            counts: FrameCounts::default(),
            pixels: PixelFrame::default(),
            hold: ColorHold::new(0),
        }
    }

    /// How many static items the grid holds.
    #[must_use]
    pub const fn static_count(&self) -> usize {
        self.statics.len()
    }

    /// The triangles of every static mesh as placed (instances counted each time).
    #[must_use]
    pub fn static_triangles(&self) -> usize {
        self.statics
            .iter()
            .map(|item| self.meshes[item.mesh].triangles().len())
            .sum()
    }

    /// The last frame's counts.
    #[must_use]
    pub const fn counts(&self) -> FrameCounts {
        self.counts
    }

    /// The last frame's pixels.
    #[must_use]
    pub const fn frame(&self) -> &FrameBuffer {
        &self.frame
    }

    /// What the billboards' raster did in the last frame.
    #[must_use]
    pub const fn surfaces(&self) -> &SurfaceRaster {
        &self.surfaces
    }

    /// The last pixel frame's counts.
    #[must_use]
    pub const fn pixel_counts(&self) -> FrameCounts {
        self.pixels.counts
    }

    /// The last pixel frame's pixels.
    #[must_use]
    pub const fn pixel_frame(&self) -> &FrameBuffer {
        &self.pixels.frame
    }

    /// Draw a frame of `input` (in a paint, which records the billboards' pictures through
    /// `cx`), two pixels per cell for half-block cells. A camera without a view (degenerate)
    /// leaves the sky.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, input: &FrameInput<'_>) {
        self.render_at(cx, input, [1, 2]);
    }

    /// Draw the same frame at `density` pixels per cell into the pixel frame, which
    /// [`Self::image`] shows: what a pixel presenter shows over the cells of [`Self::render`],
    /// with the same lights, particles, rain and billboards.
    pub fn render_pixels(
        &mut self,
        cx: &mut PaintCx<'_, '_>,
        input: &FrameInput<'_>,
        density: [u16; 2],
    ) {
        // Draw through the same code into the other buffer: swap it in, draw, swap it back.
        // The billboards' raster tags its surfaces by their order in the layout, the same in
        // both draws, so the cells' text still finds its surfaces in the half-block frame.
        std::mem::swap(&mut self.frame, &mut self.pixels.frame);
        let (horizon, sky, counts) = (self.horizon, self.sky, self.counts);
        self.render_at(cx, input, density);
        self.pixels.density = density;
        self.pixels.horizon = std::mem::replace(&mut self.horizon, horizon);
        self.pixels.sky = Some(std::mem::replace(&mut self.sky, sky));
        self.pixels.counts = std::mem::replace(&mut self.counts, counts);
        std::mem::swap(&mut self.frame, &mut self.pixels.frame);
    }

    /// The pixel frame as an image, in exact colours: its sky the gradient (and stars) the
    /// cells paint, streaked and in the palette's contrast as the last [`Self::paint`]
    /// painted the cells.
    #[must_use]
    pub fn image(&self) -> ImagePayload {
        let frame = &self.pixels.frame;
        let size = frame.pixels();
        let shade = Shade::new(
            &self.pixels.sky.unwrap_or(self.sky),
            self.pixels.horizon,
            size,
            self.pixels.density,
            self.streaks,
            self.time,
            self.access.high_contrast,
        );
        if !shade.touches_scene() && shade.sky.stars <= 0.0 {
            // Nothing but the sky's gradient to add.
            return frame.image_payload_with(|row| Some(shade.sky(row)));
        }
        // The sky's colour per row once, and the scene's pixels as they are unless the speed
        // lines or the palette touch them.
        let skies: Vec<Rgb> = (0..size.height).map(|y| shade.sky(y)).collect();
        let touches = shade.touches_scene();
        frame.image_payload_shaded(|x, y, scene| match scene {
            Some(color) if !touches => color,
            _ => shade.color(scene, skies[usize::from(y)], x, y),
        })
    }

    fn render_at(&mut self, cx: &mut PaintCx<'_, '_>, input: &FrameInput<'_>, density: [u16; 2]) {
        let look = input.look;
        let environment = look.environment();
        let camera = input.camera;
        let cells = input.cells;
        self.access = input.access;
        // Ticks: exact in a double for any game length.
        #[allow(clippy::cast_precision_loss)]
        let time = (input.tick as f64 + input.alpha) / 60.0;
        self.time = time;
        self.sky = SkyPaint {
            horizon: look.horizon,
            zenith: look.zenith,
            stars: look.stars,
            focal: 1.0,
            heading: 0.0,
        };
        let Some(view) = View::with_density(camera, cells, 2.0, density) else {
            let pixels = Size::new(
                cells.width.saturating_mul(density[0]),
                cells.height.saturating_mul(density[1]),
            );
            self.frame.resize_pixels(pixels);
            self.frame.clear(look.horizon);
            self.horizon = f64::from(pixels.height);
            self.counts = FrameCounts::default();
            return;
        };
        let lights_on = look.lights_on();
        self.raster.begin(&mut self.frame, &view, &environment);
        let eye = camera.eye;
        let far_from = far_distance(&view, look);
        let far = self.draw_statics(input, far_from, &view, &environment);
        self.lights.clear();
        self.sprites.clear();
        self.strokes.clear();
        self.draw_cars(input, &view, &environment);
        let mut skids = 0;
        if let Some(effects) = input.effects {
            skids = self.draw_skids(effects, input.tick, eye, &view, &environment);
            // How many of this view's pixel rows make one of the half-block view's.
            let pixel = (f64::from(density[1]) / 2.0).max(1.0);
            effects.draw(
                input.alpha,
                look,
                pixel_scale(pixel),
                &mut ParticleDraws {
                    sprites: &mut self.sprites,
                    streaks: &mut self.strokes,
                    lights: &mut self.lights,
                },
            );
        }
        if look.rain > 0.0 {
            self.rain(look, input, &view);
        }
        for sprite in &self.sprites {
            self.raster
                .draw_sprite(&mut self.frame, &view, &environment, sprite);
        }
        for streak in &self.strokes {
            self.raster
                .draw_streak(&mut self.frame, &view, &environment, streak);
        }
        let boards = if let Some((world, layout)) = input.boards {
            self.submit_billboards(cx, &view, &environment, world, layout);
            usize::try_from(self.surfaces.stats().surfaces).unwrap_or(0)
        } else {
            0
        };
        // The ground last: everything above it has already claimed its pixels.
        self.raster.draw(
            &mut self.frame,
            &view,
            &environment,
            &self.ground,
            &Instance::IDENTITY,
        );
        if lights_on && look.lamps > 0.02 {
            self.lamp_lights(look);
        }
        self.raster
            .light(&mut self.frame, &view, &environment, &self.lights);
        self.raster.finish(&mut self.frame, &environment);
        let flat = camera.target - camera.eye;
        let flat = Vec3::new(flat.x, 0.0, flat.z);
        self.horizon = horizon_row(&view, flat);
        self.sky.focal = view.lens().fx;
        self.sky.heading = libm::atan2(flat.x, flat.z);
        self.counts = FrameCounts {
            statics: self.visible.len(),
            far,
            cars: input.cars.len(),
            lights: self.lights.len(),
            sprites: self.sprites.len(),
            streaks: self.strokes.len(),
            skids,
            boards,
            raster: self.raster.stats(),
        };
    }

    /// The cars (those within the fog), their headlights, the ghost and the next gate.
    fn draw_cars(&mut self, input: &FrameInput<'_>, view: &View, environment: &Environment) {
        let look = input.look;
        let eye = input.camera.eye;
        // Car detail moves out as the far meshes' threshold does in a denser view (measured
        // in the day's fog, so a thicker fog does not change it).
        let detail = far_distance(view, &DAY) / far_distance_at(&DAY, 0.0);
        for car in input.cars {
            // Past the fog's end a car would be all fog colour against the sky's gradient.
            if (ground(car.pose.pos, 0.0) - eye).length() < look.view_distance {
                self.draw_car(car, eye, detail, look, view, environment);
            }
        }
        if look.lights_on() && look.headlights > 0.02 {
            self.headlights(input.cars, eye, look);
        }
        if let Some(ghost) = input.extras.ghost {
            self.draw_ghost(ghost, view, environment);
        }
        if let Some(gate) = input.extras.next_gate.and_then(|gate| self.gates.get(gate)) {
            self.raster.draw(
                &mut self.frame,
                view,
                environment,
                gate,
                &Instance::IDENTITY,
            );
        }
    }

    /// Point lights of the nearest street lamps gathered by [`Self::draw_statics`].
    fn lamp_lights(&mut self, look: &Look) {
        self.lamps
            .sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.x.total_cmp(&b.1.x)));
        for &(_, head) in self.lamps.iter().take(LAMP_LIGHTS) {
            self.lights.push(
                PointLight::new(head - Vec3::Y.scale(0.4), Rgb::new(255, 212, 150), 14.0)
                    .intensity(look.lamps * 0.5)
                    .bands(LIGHT_BANDS),
            );
        }
    }

    /// The static items the grid finds in view, nearest first, with their signals, and (with
    /// the lights on) their lit windows and lamp heads; the lamps that may light the frame are
    /// gathered on the way. Items whose centre lies past `far_from` draw their far mesh (and
    /// far glow); how many did.
    fn draw_statics(
        &mut self,
        input: &FrameInput<'_>,
        far_from: f64,
        view: &View,
        environment: &Environment,
    ) -> usize {
        let look = input.look;
        let lights_on = look.lights_on();
        self.grid.query(view, look.view_distance, &mut self.visible);
        let eye = view.camera().eye;
        self.order.clear();
        self.order.extend(self.visible.iter().map(|&id| {
            let center = self.statics[index(id)].center;
            ((center - eye).length(), id)
        }));
        // Near to far, so hidden pixels fail the depth test before they are shaded.
        self.order
            .sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        self.lamps.clear();
        let glow = Instance::IDENTITY.tinted(grey(look.windows * 0.85));
        let mut far = 0;
        for position in 0..self.order.len() {
            let (distance, id) = self.order[position];
            let item = &self.statics[index(id)];
            let afar = distance > far_from && item.far.is_some();
            let (mesh, lit) = if afar {
                (item.far.unwrap_or(item.mesh), item.far_glow)
            } else {
                (item.mesh, item.glow)
            };
            far += usize::from(afar);
            self.raster.draw(
                &mut self.frame,
                view,
                environment,
                &self.meshes[mesh],
                &item.instance,
            );
            if lights_on {
                if let Some(mesh) = lit.filter(|_| look.windows > 0.02) {
                    self.raster.draw(
                        &mut self.frame,
                        view,
                        environment,
                        &self.meshes[mesh],
                        &glow,
                    );
                }
                if let Some(head) = item.lamp.filter(|_| look.lamps > 0.02) {
                    self.raster.draw(
                        &mut self.frame,
                        view,
                        environment,
                        &self.lamp_head,
                        &item.instance,
                    );
                    if distance < LAMP_LIGHT_DISTANCE {
                        self.lamps.push((distance, head));
                    }
                }
            }
            if let Some(crossing) = item.signals {
                self.draw_signals(input.city, crossing, input.tick, view, environment);
            }
        }
        far
    }

    /// The billboards (signs and screens on gantries across the road, the `raster3d` R2 surfaces):
    /// submitted into the same depth buffer after the opaque scene and before the fog, so
    /// buildings and cars hide them and they hide what is behind.
    fn submit_billboards(
        &mut self,
        cx: &mut PaintCx<'_, '_>,
        view: &View,
        environment: &Environment,
        world: &World<'_>,
        layout: &WorldLayout,
    ) {
        self.surfaces.draw(
            cx,
            &mut self.raster,
            &mut self.frame,
            view,
            environment,
            world,
            layout,
        );
    }

    /// Skid marks within reach of `eye`, fading with their age at `tick`; how many were drawn.
    fn draw_skids(
        &mut self,
        effects: &Effects,
        tick: u64,
        eye: Vec3,
        view: &View,
        environment: &Environment,
    ) -> usize {
        let material = TextureMaterial::DECAL.two_sided(true);
        let mut drawn = 0;
        for skid in effects.skids() {
            let middle = skid.from.lerp(skid.to, 0.5);
            if (ground(middle, 0.0) - eye).length() > SKID_DISTANCE {
                continue;
            }
            let along = (skid.to - skid.from).normalized();
            let side = flat(along.perp()).scale(0.11);
            let (from, to) = (ground(skid.from, 0.0), ground(skid.to, 0.0));
            // Ages below a few thousand ticks: exact in a double.
            #[allow(clippy::cast_precision_loss)]
            let age = (tick.saturating_sub(skid.born) as f64 / SKID_LIFE as f64).min(1.0);
            let v = (age * 15.0).floor().mul_add(1.0 / 16.0, 1.0 / 32.0);
            let mut quad = TexturedQuad::new([from - side, to - side, to + side, from + side]);
            quad.uv = [[0.5, v]; 4];
            self.raster.draw_textured(
                &mut self.frame,
                view,
                environment,
                &quad,
                &self.skid,
                &material,
                SKID_TAG,
            );
            drawn += 1;
        }
        drawn
    }

    /// Rain: streaks falling through a box around the eye, fixed to the world so they do not
    /// move with the camera. Each drop is a streak along its motion relative to the player's
    /// car over a short exposure (falling, and rushing past as the car drives through it), at
    /// least a pixel wide (two in a denser view), so rain reads as streaks at any density.
    fn rain(&mut self, look: &Look, input: &FrameInput<'_>, view: &View) {
        /// How fast a drop falls (m/s).
        const FALL: f64 = 13.0;
        /// The exposure a streak shows (s).
        const EXPOSURE: f64 = 0.03;
        const BOX: f64 = 36.0;
        const TOP: f64 = 14.0;
        let full: u32 = if input.access.reduced_motion { 70 } else { 220 };
        // A share of a few hundred drops.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let drops = (f64::from(full) * look.rain.clamp(0.0, 1.0)) as u32;
        let time = self.time;
        let color = mix(look.horizon, Rgb::new(200, 210, 228), 0.5);
        let tail = mix(look.horizon, Rgb::new(200, 210, 228), 0.2);
        let eye = view.camera().eye;
        let wide = if view.pixels().width > view.cells().width {
            2.0
        } else {
            1.0
        };
        // The drops' motion seen from the player's car: falling, and coming at it as it drives.
        let moving = input
            .cars
            .iter()
            .find(|car| car.role == Role::Player)
            .map_or(Vec3::ZERO, |car| car.pose.forward().scale(car.pose.speed));
        let motion = Vec3::new(-moving.x, -FALL, -moving.z).scale(EXPOSURE);
        for drop in 0..drops {
            let bits = hash(u64::from(drop) ^ 0x5241_494E);
            let unit = |shift: u32| {
                f64::from(u16::try_from((bits >> shift) & 0xFFFF).unwrap_or(0)) / 65536.0
            };
            let x = BOX.mul_add(-0.5, eye.x) + unit(0).mul_add(BOX, -eye.x).rem_euclid(BOX);
            let z = BOX.mul_add(-0.5, eye.z) + unit(16).mul_add(BOX, -eye.z).rem_euclid(BOX);
            let y = TOP - time.mul_add(FALL, unit(32) * TOP).rem_euclid(TOP);
            let head = Vec3::new(x, y, z);
            self.strokes.push(
                Streak::new(head - motion, head, 0.012, color)
                    .tail(tail)
                    .at_least(wide),
            );
        }
    }

    fn draw_signals(
        &mut self,
        city: &City,
        crossing: u32,
        tick: u64,
        view: &View,
        environment: &Environment,
    ) {
        let Some((center, approaches)) = self.intersections.get(index(crossing)) else {
            return;
        };
        let offset = self.half_road + 1.4;
        for &dir in approaches {
            let along = dir.vec();
            let right = -along.perp();
            let pos = *center - along * offset + right * offset;
            let instance = Instance::new(Transform::at(ground(pos, 0.0)).affine());
            self.raster.draw(
                &mut self.frame,
                view,
                environment,
                &self.signal_pole,
                &instance,
            );
            let head = match city.signal(crossing, dir, tick) {
                Signal::Red => 0,
                Signal::Amber => 1,
                Signal::Green => 2,
            };
            self.raster.draw(
                &mut self.frame,
                view,
                environment,
                &self.signal_heads[head],
                &instance,
            );
        }
    }

    fn model(&mut self, size: [f64; 3]) -> usize {
        let key = size.map(f64::to_bits);
        if let Some(found) = self.models.iter().position(|model| model.size == key) {
            return found;
        }
        self.models.push(CarModel {
            size: key,
            body: car_body(size),
            far: car_box(size),
            lights: car_lights(size, false),
            brake_lights: car_lights(size, true),
            stripes: car_stripes(size),
            beacon: car_beacon(size),
        });
        self.models.len() - 1
    }

    /// Draw `car` seen from `eye`, its detail thresholds `detail` times their distances.
    fn draw_car(
        &mut self,
        car: &CarDraw,
        eye: Vec3,
        detail: f64,
        look: &Look,
        view: &View,
        environment: &Environment,
    ) {
        let model = self.model(car.size);
        let yaw = heading_yaw(car.pose.heading);
        let damage = car.damage.clamp(0.0, 1.0);
        // Dents: a wrecked car sits lower and leans.
        let lean = if car.id.0.is_multiple_of(2) {
            0.05
        } else {
            -0.05
        } * damage;
        let body = Transform::at(ground(car.pose.pos, 0.0))
            .rotated(yaw, 0.0, lean)
            .scaled(Vec3::new(1.0, damage.mul_add(-0.14, 1.0), 1.0))
            .affine();
        let paint = darken(
            paint_for(car.role, car.paint, self.access.high_contrast),
            damage * 0.6,
        );
        let instance = Instance::new(body).tinted(paint);
        let models = &self.models[model];
        let distance = (ground(car.pose.pos, 0.0) - eye).length();
        let boxed = distance > CAR_BOX_DISTANCE * detail;
        let mesh = if boxed { &models.far } else { &models.body };
        self.raster
            .draw(&mut self.frame, view, environment, mesh, &instance);
        // The player's stripes and a rival's beacon tell them apart by shape, not only by
        // colour (and from far away: the beacon stays on a car drawn as a box).
        match car.role {
            Role::Player if !boxed => self.raster.draw(
                &mut self.frame,
                view,
                environment,
                &models.stripes,
                &Instance::new(body),
            ),
            Role::Rival(_) => self.raster.draw(
                &mut self.frame,
                view,
                environment,
                &models.beacon,
                &Instance::new(body),
            ),
            Role::Player | Role::Traffic => {}
        }
        if distance > CAR_DETAIL_DISTANCE * detail {
            return;
        }
        let lights = if car.braking {
            &models.brake_lights
        } else {
            &models.lights
        };
        self.raster.draw(
            &mut self.frame,
            view,
            environment,
            lights,
            &Instance::new(body),
        );
        let [length, width, height] = car.size;
        let forward = Vec2::from_angle(car.pose.heading);
        let right = -forward.perp();
        if look.lights_on() && look.headlights > 0.02 && distance > TAIL_GLOW_DISTANCE {
            // Away from the camera, tail lights glow as dots a little larger than the lamps
            // (larger and brighter when braking), so a car ahead at night reads as its lights.
            let (size, color) = if car.braking {
                (0.5, Rgb::new(255, 70, 50))
            } else {
                (0.34, Rgb::new(214, 40, 32))
            };
            let y = height.mul_add(0.36, 0.3) - 0.2;
            for side in [-1.0, 1.0] {
                let at = car.pose.pos - forward * length.mul_add(0.5, 0.08)
                    + right * (side * width.mul_add(0.5, -0.32));
                self.sprites.push(Sprite::new(ground(at, y), size, color));
            }
        }
        for (side, end) in [(1.0, 1.0), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
            let pos = car.pose.pos
                + forward * (end * length * 0.32)
                + right * (side * width.mul_add(0.5, -0.12));
            // A wheel turned left (a positive angle) turns the yaw the same way as a left turn.
            let steer = if end > 0.0 { car.wheel_angle } else { 0.0 };
            let wheel = Transform::at(ground(pos, WHEEL_RADIUS))
                .rotated(yaw + steer, 0.0, std::f64::consts::FRAC_PI_2)
                .affine();
            self.raster.draw(
                &mut self.frame,
                view,
                environment,
                &self.wheel,
                &Instance::new(wheel),
            );
        }
    }

    /// Headlight cones of the cars nearest `eye` (the player's always).
    fn headlights(&mut self, cars: &[CarDraw], eye: Vec3, look: &Look) {
        let mut near: Vec<(f64, usize)> = cars
            .iter()
            .enumerate()
            .filter_map(|(index, car)| {
                let distance = (ground(car.pose.pos, 0.0) - eye).length();
                let first = car.role == Role::Player;
                (first || distance < HEADLIGHT_DISTANCE)
                    .then_some((if first { -1.0 } else { distance }, index))
            })
            .collect();
        near.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        for &(_, index) in near.iter().take(HEADLIGHTS) {
            let car = &cars[index];
            let forward = car.pose.forward();
            let front = car.pose.point(car.size[0].mul_add(0.5, 0.2), 0.75);
            self.lights.push(
                PointLight::new(front, Rgb::new(255, 240, 214), 30.0)
                    .intensity(look.headlights * 0.38)
                    .bands(LIGHT_BANDS)
                    .spot(forward - Vec3::Y.scale(0.1), 0.22, 0.42),
            );
        }
    }

    fn draw_ghost(&mut self, ghost: Pose, view: &View, environment: &Environment) {
        let model = self.model(GHOST_SIZE);
        let yaw = heading_yaw(ghost.heading);
        let instance = Instance::new(Transform::at(ground(ghost.pos, 0.0)).yawed(yaw).affine())
            .tinted(Rgb::new(170, 220, 255));
        // A screen door: every other pixel or so, so the road and cars show through it.
        self.raster.draw_dithered(
            &mut self.frame,
            view,
            environment,
            &self.models[model].body,
            &instance,
            0.45,
        );
    }

    /// Paint the last frame with its top-left cell at local `(x, y)`: half blocks, two pixels
    /// per cell, the sky a gradient from the horizon up (with stars at night), under
    /// `paint.options` (after the lighting, the speed lines and the high-contrast palette);
    /// `paint.speed_lines` (0 to 1) streaks the edges of the view; with a `paint.hold`
    /// threshold, a cell whose pixels moved less than that keeps what it showed (see
    /// [`ColorHold`]). Then, with `paint.boards`, the cells of billboards seen cell for cell,
    /// as text.
    pub fn paint(&mut self, cx: &mut PaintCx<'_, '_>, x: i32, y: i64, paint: ScenePaint<'_>) {
        let ScenePaint {
            options,
            hold,
            speed_lines,
            boards,
        } = paint;
        let cells = self.frame.cells();
        if self.hold.threshold() != hold {
            self.hold = ColorHold::new(hold);
        }
        self.hold.resize(cells);
        self.streaks = speed_lines.clamp(0.0, 1.0);
        let shade = Shade::new(
            &self.sky,
            self.horizon,
            self.frame.pixels(),
            [1, 2],
            self.streaks,
            self.time,
            self.access.high_contrast,
        );
        for row in 0..cells.height {
            let (upper_y, lower_y) = (row * 2, row * 2 + 1);
            let sky_upper = shade.sky(upper_y);
            let sky_lower = shade.sky(lower_y);
            for column in 0..cells.width {
                let pixel = |py: u16, sky_color: Rgb| {
                    let scene = self
                        .frame
                        .depth(column, py)
                        .and_then(|_| self.frame.pixel(column, py));
                    shade.color(scene, sky_color, column, py)
                };
                let mut shown = [pixel(upper_y, sky_upper), pixel(lower_y, sky_lower)];
                if hold > 0 {
                    shown = self.hold.hold(column, row, shown);
                }
                let upper = options.color(shown[0], column, upper_y);
                let lower = options.color(shown[1], column, lower_y);
                let (symbol, style) = if upper == lower {
                    (" ", Style::new().bg(lower))
                } else {
                    ("▀", Style::new().fg(upper).bg(lower))
                };
                cx.replace_cell(
                    x.saturating_add(i32::from(column)),
                    y.saturating_add(i64::from(row)),
                    symbol,
                    style,
                );
            }
        }
        if let Some(layout) = boards {
            self.surfaces.paint_text(cx, &self.frame, layout);
        }
    }
}

/// How a frame's pixels become what is shown: the sky's gradient and stars where nothing was
/// drawn, then the speed lines and the high-contrast palette. The same for the half-block
/// cells and the full-resolution image, so both show the same view.
struct Shade {
    sky: SkyPaint,
    horizon: f64,
    size: [f64; 2],
    /// Pixels per cell.
    density: [u16; 2],
    /// Where the stars' columns start, in half-block columns, for the camera's heading.
    shift: i64,
    streaks: f64,
    phase: f64,
    contrast: bool,
}

impl Shade {
    fn new(
        sky: &SkyPaint,
        horizon: f64,
        size: Size,
        density: [u16; 2],
        streaks: f64,
        phase: f64,
        contrast: bool,
    ) -> Self {
        // The column a star at a fixed heading lands on shifts by the turn times the focal
        // length; rounding makes it whole. The heading (`atan2(x, z)`) grows as the camera
        // turns left, which carries the stars right: a star drawn from sky column `x + shift`
        // moves right as `shift` falls. A heading of a few radians times a focal length of a
        // few hundred pixels.
        #[allow(clippy::cast_possible_truncation)]
        let shift = (-sky.heading * sky.focal / f64::from(density[0].max(1))).round() as i64;
        Self {
            sky: *sky,
            horizon,
            size: [f64::from(size.width.max(1)), f64::from(size.height.max(1))],
            density: [density[0].max(1), (density[1] / 2).max(1)],
            shift,
            streaks,
            phase,
            contrast,
        }
    }

    /// Whether anything but the sky changes what a pixel shows (speed lines, the
    /// high-contrast palette).
    fn touches_scene(&self) -> bool {
        self.streaks > 0.0 || self.contrast
    }

    /// The sky at pixel row `y`.
    fn sky(&self, y: u16) -> Rgb {
        sky(&self.sky, self.horizon, f64::from(y), self.size[1])
    }

    /// What pixel `(x, y)` shows: `scene` where something was drawn, else `sky_color` (row
    /// `y`'s) with the stars, then streaked and in the palette's contrast. Stars are the size
    /// of a half block's pixel at any density.
    fn color(&self, scene: Option<Rgb>, sky_color: Rgb, x: u16, y: u16) -> Rgb {
        let star_pixel = f64::from(self.density[1]);
        let mut color = match scene {
            Some(color) => color,
            None if self.sky.stars > 0.0
                && f64::from(y) < star_pixel.mul_add(-3.0, self.horizon) =>
            {
                star(
                    sky_color,
                    i64::from(x / self.density[0]) + self.shift,
                    y / self.density[1],
                    self.sky.stars,
                )
            }
            None => sky_color,
        };
        if self.streaks > 0.0 {
            color = streak(
                color,
                f64::from(x),
                f64::from(y),
                self.size[0],
                self.size[1],
                self.streaks,
                self.phase,
            );
        }
        if self.contrast {
            color = high_contrast(color);
        }
        color
    }
}

/// The least size particles keep, in this view's pixels, for `pixel` of them per half-block
/// pixel: the same on screen as at two pixels per cell, but half as much in a denser view,
/// whose pixels are finer.
fn pixel_scale(pixel: f64) -> f64 {
    if pixel > 1.0 { pixel * 0.5 } else { 1.0 }
}

/// The pixel row of the horizon straight ahead (along the ground direction `flat`): above the
/// buffer when the camera looks down past it, below it when it looks up.
fn horizon_row(view: &View, flat: Vec3) -> f64 {
    let camera = view.camera();
    let eye = camera.eye;
    flat.normalized()
        .and_then(|forward| {
            view.project(eye.add_scaled(forward, FAR_HORIZON) - Vec3::Y.scale(eye.y))
        })
        .map_or_else(
            || {
                if camera.target.y < camera.eye.y {
                    -1.0
                } else {
                    f64::from(view.pixels().height)
                }
            },
            |[_, y]| y,
        )
}

/// A grey of `level` (0 black, 1 white): a tint that dims what it multiplies.
fn grey(level: f64) -> Rgb {
    let value = to_channel(level.clamp(0.0, 1.0) * 255.0);
    Rgb::new(value, value, value)
}

/// `from` moved `t` of the way to `to`.
fn darken_toward(from: Rgb, to: Rgb, t: f64) -> Rgb {
    mix(from, to, t)
}

/// The sky at pixel row `y`: the horizon colour at and below the horizon, toward the zenith
/// colour over most of the rows above it.
fn sky(paint: &SkyPaint, horizon: f64, y: f64, pixels: f64) -> Rgb {
    let t = ((horizon - y) / (pixels * 0.8)).clamp(0.0, 1.0);
    mix(paint.horizon, paint.zenith, t)
}

/// A star (or the sky) at sky column `x` (shifted with the camera's heading) and pixel row `y`.
fn star(sky: Rgb, x: i64, y: u16, amount: f64) -> Rgb {
    let bits = hash(x.cast_unsigned() ^ (u64::from(y) << 40) ^ 0x5354_4152);
    if !bits.is_multiple_of(149) {
        return sky;
    }
    let brightness = f64::from(u8::try_from((bits >> 8) & 0xFF).unwrap_or(0)) / 255.0;
    mix(
        sky,
        Rgb::new(236, 240, 255),
        amount * brightness.mul_add(0.6, 0.4),
    )
}

/// Speed lines: faint streaks radiating from the middle of the view, near its edges.
fn streak(color: Rgb, x: f64, y: f64, width: f64, height: f64, strength: f64, phase: f64) -> Rgb {
    let (dx, dy) = ((x + 0.5) / width - 0.5, (y + 0.5) / height - 0.5);
    let squared = dx.mul_add(dx, dy * dy);
    // Inside the ring (a radius of 0.72 is 0.36 from the middle), without a square root.
    if squared < 0.36 * 0.36 {
        return color;
    }
    let radius = libm::sqrt(squared) * 2.0;
    if radius < 0.72 {
        return color;
    }
    let angle = libm::atan2(dy, dx);
    // A ray index around the circle: one of 56.
    #[allow(clippy::cast_possible_truncation)]
    let ray = ((angle / std::f64::consts::TAU + 0.5) * 56.0).floor() as i64;
    let bits = hash(ray.cast_unsigned() ^ 0x0053_5045_4544);
    if !bits.is_multiple_of(3) {
        return color;
    }
    let offset = f64::from(u8::try_from((bits >> 8) & 0xFF).unwrap_or(0)) / 255.0;
    let along = radius
        .mul_add(5.0, (-phase).mul_add(2.0, -offset))
        .rem_euclid(1.0);
    if along > 0.45 {
        return color;
    }
    let amount = strength * ((radius - 0.72) / 0.5).min(1.0) * 0.35;
    mix(color, Rgb::new(236, 240, 248), amount)
}

/// Add a static item of `mesh` (and `far`, its mesh from afar) unless it is empty; the item
/// added.
fn add_static(
    meshes: &mut Vec<Mesh>,
    statics: &mut Vec<Static>,
    mesh: Mesh,
    far: Option<Mesh>,
    signals: Option<u32>,
) -> Option<usize> {
    if mesh.triangles().is_empty() {
        return None;
    }
    let center = mesh
        .bounding_sphere()
        .map_or(Vec3::ZERO, |(center, _)| center);
    let far = far.map(|far| push_mesh(meshes, far));
    statics.push(Static {
        mesh: push_mesh(meshes, mesh),
        far,
        instance: Instance::IDENTITY,
        center,
        signals,
        glow: None,
        far_glow: None,
        lamp: None,
    });
    Some(statics.len() - 1)
}

/// Add `mesh`; its index.
fn push_mesh(meshes: &mut Vec<Mesh>, mesh: Mesh) -> usize {
    meshes.push(mesh);
    meshes.len() - 1
}

/// Add `glow` (unless it is empty); its index.
fn push_glow(meshes: &mut Vec<Mesh>, glow: Mesh) -> Option<usize> {
    (!glow.triangles().is_empty()).then(|| push_mesh(meshes, glow))
}

/// An unlit mesh, for what glows.
const fn glow_mesh() -> Mesh {
    Mesh::new().with_material(Material::DEFAULT.shading(Shading::Unlit))
}

/// Every building (each on its own, so whether it is drawn from afar depends on its own
/// distance, not on the middle of its block) with its far mesh and lit windows, and every road
/// with its far mesh (asphalt without markings).
fn push_buildings_and_roads(city: &City, meshes: &mut Vec<Mesh>, statics: &mut Vec<Static>) {
    for (number, building) in city.buildings.iter().enumerate() {
        let (mut near, mut far) = (Mesh::new(), Mesh::new());
        push_building(&mut near, building);
        push_building_far(&mut far, building);
        let (mut glow, mut far_glow) = (glow_mesh(), glow_mesh());
        push_windows(&mut glow, &mut far_glow, building, number as u64);
        if let Some(item) = add_static(meshes, statics, near, Some(far), None) {
            statics[item].glow = push_glow(meshes, glow);
            statics[item].far_glow = push_glow(meshes, far_glow);
        }
    }
    for road in &city.roads {
        let mut far = Mesh::new();
        strip(
            &mut far,
            road.start,
            road.end,
            road.half_width,
            0.0,
            ASPHALT,
        );
        add_static(meshes, statics, road_mesh(city, road), Some(far), None);
    }
}

/// Every static item of `city`: baked blocks, buildings (each on its own, with its far mesh
/// and lit windows), roads, intersections and barriers, and instanced trees and lamps, with
/// the meshes they draw.
fn build_statics(city: &City) -> (Vec<Mesh>, Vec<Static>) {
    let mut meshes = Vec::new();
    let mut statics = Vec::new();
    let add = add_static;
    for block in &city.blocks {
        add(
            &mut meshes,
            &mut statics,
            block_mesh(city, block),
            None,
            None,
        );
    }
    push_buildings_and_roads(city, &mut meshes, &mut statics);
    for (index, crossing) in city.intersections.iter().enumerate() {
        let half = city.road_width * 0.5;
        let mut mesh = Mesh::new();
        strip(
            &mut mesh,
            crossing.center - Vec2::new(half, 0.0),
            crossing.center + Vec2::new(half, 0.0),
            half,
            0.0,
            JUNCTION,
        );
        add(
            &mut meshes,
            &mut statics,
            mesh,
            None,
            u32::try_from(index)
                .ok()
                .filter(|_| !crossing.approaches.is_empty()),
        );
    }
    let mut barriers = Mesh::new();
    for obstacle in &city.obstacles {
        if obstacle.kind == ObstacleKind::Barrier {
            push_barrier(&mut barriers, obstacle);
            if barriers.triangles().len() > 400 {
                add(
                    &mut meshes,
                    &mut statics,
                    std::mem::take(&mut barriers),
                    None,
                    None,
                );
            }
        }
    }
    add(&mut meshes, &mut statics, barriers, None, None);

    // Shared meshes, instanced.
    let tree = meshes.len();
    meshes.push(tree_mesh());
    let lamp = meshes.len();
    meshes.push(lamp_mesh());
    for item in &city.trees {
        let instance = Instance::new(
            Transform::at(ground(item.pos, 0.0))
                .scaled(Vec3::new(item.crown_radius, item.height, item.crown_radius))
                .affine(),
        );
        statics.push(Static {
            mesh: tree,
            far: None,
            instance,
            center: ground(item.pos, item.height * 0.6),
            signals: None,
            glow: None,
            far_glow: None,
            lamp: None,
        });
    }
    for item in &city.lamps {
        let yaw = yaw_toward(item.facing);
        let instance = Instance::new(
            Transform::at(ground(item.pos, 0.0))
                .yawed(yaw)
                .scaled(Vec3::new(1.0, item.height / LAMP_HEIGHT, 1.0))
                .affine(),
        );
        let head = item.height / LAMP_HEIGHT * (LAMP_HEIGHT - 0.16);
        statics.push(Static {
            mesh: lamp,
            far: None,
            instance,
            center: ground(item.pos, item.height * 0.5),
            signals: None,
            glow: None,
            far_glow: None,
            lamp: Some(ground(item.pos + item.facing * 1.35, head)),
        });
    }

    (meshes, statics)
}

/// How far ahead the horizon is sampled (m).
const FAR_HORIZON: f64 = 10_000.0;
/// The ghost's body (the sports car's).
const GHOST_SIZE: [f64; 3] = [4.4, 1.9, 1.3];
/// The lamp mesh's own height (m); instances scale it.
const LAMP_HEIGHT: f64 = 6.0;
/// Wheel radius (m).
const WHEEL_RADIUS: f64 = 0.34;

/// How far (m) a static item's centre must be from the camera of `view` for its far mesh in
/// `look`'s fog: past [`far_distance_at`], and past where a storey is [`FAR_STOREY_PIXELS`]
/// tall, so a denser view (a larger terminal, a pixel presenter's image) keeps window bands as
/// far as they show.
fn far_distance(view: &View, look: &Look) -> f64 {
    far_distance_at(look, STOREY * view.lens().fy / FAR_STOREY_PIXELS)
}

/// Where `look`'s fog hides [`FAR_SHARE`] of the colour, or `at_least`.
fn far_distance_at(look: &Look, at_least: f64) -> f64 {
    let fog = match look.fog {
        Fog::Linear { start, end } => (end - start).mul_add(FAR_SHARE, start),
        Fog::Exponential { density } => -libm::log(1.0 - FAR_SHARE) / density.max(f64::EPSILON),
        Fog::None => look.view_distance * FAR_SHARE,
    };
    fog.max(at_least)
}

fn index(id: u32) -> usize {
    usize::try_from(id).unwrap_or(usize::MAX)
}

/// How many of `start`, `start + step`, ... are at most `last` (0 when `start` is beyond it).
// The count is small, non-negative and whole before the cast.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn steps(start: f64, step: f64, last: f64) -> u32 {
    if last < start || step <= 0.0 {
        0
    } else {
        (((last - start) / step).floor() + 1.0).min(10_000.0) as u32
    }
}

/// `a` moved `t` of the way to `b`, per channel.
#[must_use]
pub fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let channel = |a: u8, b: u8| {
        let value = (f64::from(b) - f64::from(a)).mul_add(t, f64::from(a));
        to_channel(value)
    };
    Rgb::new(channel(a.r, b.r), channel(a.g, b.g), channel(a.b, b.b))
}

/// `color` darkened by `amount` (0 unchanged, 1 black).
#[must_use]
pub fn darken(color: Rgb, amount: f64) -> Rgb {
    mix(color, Rgb::new(28, 24, 22), amount.clamp(0.0, 1.0))
}

// A colour channel rounded and clamped to 0..=255: the cast cannot truncate.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
const fn to_channel(value: f64) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

/// A car's paint (in the normal palette).
#[must_use]
pub fn paint_of(role: Role, paint: u32) -> Rgb {
    paint_for(role, paint, false)
}

/// A car's paint, told apart by more than hue so colour-blind players can too: the player is
/// a bright orange (with white roof stripes), rivals are saturated blues, purples and pinks
/// (with a glowing roof beacon), and traffic is dull, low-saturation greys, beiges and muted
/// tones. The high-contrast palette makes the player brighter still, every rival one vivid
/// blue and all traffic one mid grey.
#[must_use]
pub fn paint_for(role: Role, paint: u32, high_contrast: bool) -> Rgb {
    const RIVALS: [Rgb; 6] = [
        Rgb::new(30, 110, 230),
        Rgb::new(86, 180, 233),
        Rgb::new(160, 80, 220),
        Rgb::new(204, 121, 167),
        Rgb::new(70, 70, 200),
        Rgb::new(232, 232, 240),
    ];
    const TRAFFIC: [Rgb; 8] = [
        Rgb::new(160, 160, 164),
        Rgb::new(96, 100, 108),
        Rgb::new(128, 106, 100),
        Rgb::new(84, 92, 108),
        Rgb::new(190, 184, 170),
        Rgb::new(110, 116, 100),
        Rgb::new(52, 52, 56),
        Rgb::new(136, 122, 104),
    ];
    let pick = |len: usize| usize::try_from(paint).unwrap_or(0) % len;
    match (role, high_contrast) {
        (Role::Player, false) => Rgb::new(240, 96, 36),
        (Role::Player, true) => Rgb::new(255, 150, 0),
        (Role::Rival(_), false) => RIVALS[pick(RIVALS.len())],
        (Role::Rival(_), true) => Rgb::new(0, 150, 255),
        (Role::Traffic, false) => TRAFFIC[pick(TRAFFIC.len())],
        (Role::Traffic, true) => Rgb::new(120, 120, 124),
    }
}

/// The six face colours of a box whose sides are `side`, top `top` and bottom dark.
const fn faces(side: Rgb, top: Rgb) -> [Rgb; 6] {
    [side, side, top, DARK, side, side]
}

/// A flat strip on the ground from `a` to `b`, `half_width` to each side, at height `y`, facing
/// up.
fn strip(mesh: &mut Mesh, a: Vec2, b: Vec2, half_width: f64, y: f64, color: Rgb) {
    // Counter-clockwise seen from above in the world: its right side first.
    let right = -(b - a).normalized().perp() * half_width;
    let corners = [a + right, b + right, b - right, a - right].map(|point| ground(point, y));
    mesh.push_quad(corners, color);
}

/// The world corners (least, greatest) of the axis-aligned box over the ground rectangle
/// `min`..`max` between heights `y0` and `y1` ([`ground`] turns the game's `z` around, so its
/// least `z` comes from `max`).
fn ground_box(min: Vec2, max: Vec2, y0: f64, y1: f64) -> (Vec3, Vec3) {
    (Vec3::new(min.x, y0, -max.z), Vec3::new(max.x, y1, -min.z))
}

/// The four walls of the box over the ground rectangle `min`..`max` between heights `y0` and
/// `y1`.
fn push_walls(mesh: &mut Mesh, min: Vec2, max: Vec2, y0: f64, y1: f64, color: Rgb) {
    let (low, high) = ground_box(min, max, y0, y1);
    let corner = |x: bool, y: bool, z: bool| {
        Vec3::new(
            if x { high.x } else { low.x },
            if y { high.y } else { low.y },
            if z { high.z } else { low.z },
        )
    };
    let (t, f) = (true, false);
    for face in [
        [
            corner(t, f, t),
            corner(t, f, f),
            corner(t, t, f),
            corner(t, t, t),
        ],
        [
            corner(f, f, f),
            corner(f, f, t),
            corner(f, t, t),
            corner(f, t, f),
        ],
        [
            corner(f, f, t),
            corner(t, f, t),
            corner(t, t, t),
            corner(f, t, t),
        ],
        [
            corner(t, f, f),
            corner(f, f, f),
            corner(f, t, f),
            corner(t, t, f),
        ],
    ] {
        mesh.push_quad(face, color);
    }
}

/// A box on the ground plane turned along `axis` (its local `x`), `half` its half extents.
fn push_turned_box(
    mesh: &mut Mesh,
    center: Vec2,
    axis: Vec2,
    half: Vec2,
    heights: (f64, f64),
    side: Rgb,
    top: Rgb,
) {
    // Its local `z` is the right of `axis`: in the world, `axis`, up and its right turn as `x`,
    // `y` and `z` do, so the faces below keep their winding.
    let across = -axis.perp();
    let corner = |x: bool, y: bool, z: bool| {
        let point = center
            + axis * if x { half.x } else { -half.x }
            + across * if z { half.z } else { -half.z };
        ground(point, if y { heights.1 } else { heights.0 })
    };
    let (t, f) = (true, false);
    let quads = [
        (
            [
                corner(t, f, t),
                corner(t, f, f),
                corner(t, t, f),
                corner(t, t, t),
            ],
            side,
        ),
        (
            [
                corner(f, f, f),
                corner(f, f, t),
                corner(f, t, t),
                corner(f, t, f),
            ],
            side,
        ),
        (
            [
                corner(f, t, t),
                corner(t, t, t),
                corner(t, t, f),
                corner(f, t, f),
            ],
            top,
        ),
        (
            [
                corner(f, f, t),
                corner(t, f, t),
                corner(t, t, t),
                corner(f, t, t),
            ],
            side,
        ),
        (
            [
                corner(t, f, f),
                corner(f, f, f),
                corner(f, t, f),
                corner(t, t, f),
            ],
            side,
        ),
    ];
    for (quad, color) in quads {
        mesh.push_quad(quad, color);
    }
}

/// A block: its kerb slab and sidewalk, and its lot (a park or a plaza; buildings are added
/// by [`push_building`]).
fn block_mesh(city: &City, block: &crate::game::city::Block) -> Mesh {
    let mut mesh = Mesh::new();
    let area = block.area;
    let (low, high) = ground_box(area.min, area.max, -0.05, 0.15);
    mesh.push_cuboid(low, high, faces(KERB_SIDE, KERB_TOP));
    let lot = block.lot;
    let color = match block.kind {
        crate::game::city::BlockKind::Park => PARK,
        crate::game::city::BlockKind::Buildings => PLAZA,
    };
    let middle = lot.center();
    strip(
        &mut mesh,
        Vec2::new(lot.min.x, middle.z),
        Vec2::new(lot.max.x, middle.z),
        lot.depth() * 0.5,
        0.16,
        color,
    );
    let _ = city;
    mesh
}

/// The facade palette (walls).
const WALLS: [Rgb; 8] = [
    Rgb::new(198, 178, 150),
    Rgb::new(152, 160, 170),
    Rgb::new(178, 112, 92),
    Rgb::new(122, 136, 150),
    Rgb::new(208, 202, 188),
    Rgb::new(114, 126, 110),
    Rgb::new(170, 150, 176),
    Rgb::new(96, 110, 132),
];
/// Window colours.
const WINDOWS: [Rgb; 3] = [
    Rgb::new(52, 66, 90),
    Rgb::new(74, 92, 112),
    Rgb::new(42, 54, 70),
];

/// A building: a shopfront, then floors of wall and window bands, a roof, and a plant room on
/// tall ones.
fn push_building(mesh: &mut Mesh, building: &Building) {
    let style = usize::try_from(building.style).unwrap_or(0);
    let wall = WALLS[style % WALLS.len()];
    let window = WINDOWS[(style / WALLS.len()) % WINDOWS.len()];
    let glass_tower = style % WALLS.len() == 7;
    let (min, max) = (building.footprint.min, building.footprint.max);
    let height = building.height.max(4.0);
    let storey = [3.1, 3.4, 3.7][style % 3];
    // Shopfront.
    push_walls(mesh, min, max, 0.0, 0.8, darken(wall, 0.35));
    push_walls(
        mesh,
        min,
        max,
        0.8,
        3.4_f64.min(height),
        Rgb::new(86, 100, 112),
    );
    let floors = steps(3.4, storey, height - 0.5 - storey);
    let (spandrel, glass) = if glass_tower {
        (0.5, storey - 0.5)
    } else {
        (1.1, storey - 1.1)
    };
    for floor in 0..floors {
        let y = f64::from(floor).mul_add(storey, 3.4);
        push_walls(mesh, min, max, y, y + spandrel, wall);
        push_walls(mesh, min, max, y + spandrel, y + spandrel + glass, window);
    }
    let y = f64::from(floors).mul_add(storey, 3.4);
    if y < height {
        push_walls(mesh, min, max, y, height, wall);
    }
    let roof = darken(wall, 0.3);
    let middle = building.footprint.center();
    strip(
        mesh,
        Vec2::new(min.x, middle.z),
        Vec2::new(max.x, middle.z),
        building.footprint.depth() * 0.5,
        height,
        roof,
    );
    if height > 28.0 {
        let half = building.footprint.half() * 0.35;
        let (low, high) = ground_box(middle - half, middle + half, height, height + 3.0);
        mesh.push_cuboid(
            low,
            high,
            faces(Rgb::new(130, 132, 136), Rgb::new(110, 112, 116)),
        );
    }
}

fn push_building_far(mesh: &mut Mesh, building: &Building) {
    let style = usize::try_from(building.style).unwrap_or(0);
    let wall = WALLS[style % WALLS.len()];
    let window = WINDOWS[(style / WALLS.len()) % WINDOWS.len()];
    let glass_tower = style % WALLS.len() == 7;
    let (min, max) = (building.footprint.min, building.footprint.max);
    let height = building.height.max(4.0);
    let storey = [3.1, 3.4, 3.7][style % 3];
    let glass = if glass_tower {
        (storey - 0.5) / storey
    } else {
        (storey - 1.1) / storey
    };
    push_walls(
        mesh,
        min,
        max,
        0.0,
        3.4_f64.min(height),
        Rgb::new(86, 100, 112),
    );
    if height > 3.4 {
        push_walls(mesh, min, max, 3.4, height, mix(wall, window, glass));
    }
    let middle = building.footprint.center();
    strip(
        mesh,
        Vec2::new(min.x, middle.z),
        Vec2::new(max.x, middle.z),
        building.footprint.depth() * 0.5,
        height,
        darken(wall, 0.3),
    );
    if height > 28.0 {
        let half = building.footprint.half() * 0.35;
        let (low, high) = ground_box(middle - half, middle + half, height, height + 3.0);
        mesh.push_cuboid(
            low,
            high,
            faces(Rgb::new(130, 132, 136), Rgb::new(110, 112, 116)),
        );
    }
}

/// A road between two intersections: asphalt, the double centre line, dashed lane lines,
/// stop lines and zebra crossings at both ends.
fn road_mesh(city: &City, road: &crate::game::city::Road) -> Mesh {
    let mut mesh = Mesh::new();
    let along = (road.end - road.start).normalized();
    let left = along.perp();
    let half = road.half_width;
    strip(&mut mesh, road.start, road.end, half, 0.0, ASPHALT);
    for offset in [-0.16, 0.16] {
        strip(
            &mut mesh,
            road.start + left * offset,
            road.end + left * offset,
            0.07,
            0.012,
            CENTRE_LINE,
        );
    }
    let length = road.start.distance(road.end);
    let lane = city.config.lane_width;
    for k in 1..city.config.lanes_per_direction {
        for side in [-1.0, 1.0] {
            let offset = left * (side * lane * f64::from(k));
            for dash in 0..steps(5.0, 7.0, length - 8.0) {
                let s = f64::from(dash).mul_add(7.0, 5.0);
                strip(
                    &mut mesh,
                    road.start + along * s + offset,
                    road.start + along * (s + 3.0) + offset,
                    0.08,
                    0.012,
                    MARKING,
                );
            }
        }
    }
    // Traffic keeps right: travelling along the road it is on the right (−left) side and stops
    // before the end; travelling back it is on the left side and stops before the start.
    for (at, toward, side) in [(road.end, -along, -1.0), (road.start, along, 1.0)] {
        let stop = at + toward * 4.2;
        strip(
            &mut mesh,
            stop,
            stop + left * (side * half),
            0.22,
            0.012,
            MARKING,
        );
        // Zebra crossing across the whole road.
        for stripe in 0..steps(-half + 0.6, 1.1, half - 0.5) {
            let across = f64::from(stripe).mul_add(1.1, -half + 0.6);
            let start = at + toward * 0.6 + left * (across + 0.25);
            strip(&mut mesh, start, start + toward * 3.0, 0.25, 0.012, MARKING);
        }
    }
    mesh
}

/// A barrier: red and white blocks along the box.
fn push_barrier(mesh: &mut Mesh, obstacle: &crate::game::city::Obstacle) {
    let shape = &obstacle.shape;
    let axis = shape.axes[0];
    let length = shape.half.x * 2.0;
    let count = steps(0.0, 3.0, length - 3.0).max(1);
    let piece = length / f64::from(count);
    for k in 0..count {
        let s = (f64::from(k) + 0.5).mul_add(piece, -shape.half.x);
        let color = if k % 2 == 0 {
            Rgb::new(190, 44, 40)
        } else {
            Rgb::new(228, 228, 224)
        };
        push_turned_box(
            mesh,
            shape.center + axis * s,
            axis,
            Vec2::new(piece * 0.5, shape.half.z),
            (0.0, obstacle.height),
            color,
            color,
        );
    }
}

/// A tree of unit size (scaled by its instance): a trunk and a faceted crown.
fn tree_mesh() -> Mesh {
    let mut mesh = Mesh::cylinder(Vec3::ZERO, 0.16, 0.45, 5, Rgb::new(98, 72, 50));
    let top = mesh.push_vertex(Vec3::new(0.0, 1.0, 0.0), PARK);
    let bottom = mesh.push_vertex(Vec3::new(0.0, 0.34, 0.0), PARK);
    let ring: Vec<u32> = (0..6)
        .map(|k| {
            let angle = std::f64::consts::TAU * f64::from(k) / 6.0;
            mesh.push_vertex(Vec3::new(libm::sin(angle), 0.62, libm::cos(angle)), PARK)
        })
        .collect();
    let shades = [Rgb::new(66, 124, 58), Rgb::new(56, 108, 50)];
    for k in 0..ring.len() {
        let (a, b) = (ring[k], ring[(k + 1) % ring.len()]);
        mesh.push_triangle([top, a, b], Some(shades[k % 2]));
        mesh.push_triangle([bottom, b, a], Some(shades[(k + 1) % 2]));
    }
    mesh
}

/// A street lamp of [`LAMP_HEIGHT`], its arm reaching along `+z`.
fn lamp_mesh() -> Mesh {
    let mut mesh = Mesh::cylinder(Vec3::ZERO, 0.09, LAMP_HEIGHT, 5, Rgb::new(118, 122, 128));
    mesh.push_cuboid(
        Vec3::new(-0.05, LAMP_HEIGHT - 0.12, 0.0),
        Vec3::new(0.05, LAMP_HEIGHT, 1.4),
        faces(Rgb::new(118, 122, 128), Rgb::new(118, 122, 128)),
    );
    mesh.push_cuboid(
        Vec3::new(-0.18, LAMP_HEIGHT - 0.26, 1.1),
        Vec3::new(0.18, LAMP_HEIGHT - 0.06, 1.6),
        [Rgb::new(250, 238, 196); 6],
    );
    mesh
}

/// A signal pole.
fn signal_pole_mesh() -> Mesh {
    Mesh::cylinder(Vec3::ZERO, 0.1, 2.4, 5, Rgb::new(64, 66, 70))
}

/// A signal head showing `lit`: three lamps, the lit one glowing.
fn signal_head_mesh(lit: Signal) -> Mesh {
    let mut mesh = Mesh::new().with_material(Material::DEFAULT.emissive(0.85));
    let lamps = [
        (Signal::Red, 3.15, Rgb::new(255, 50, 40)),
        (Signal::Amber, 2.85, Rgb::new(255, 180, 30)),
        (Signal::Green, 2.55, Rgb::new(60, 230, 90)),
    ];
    for (signal, y, color) in lamps {
        let color = if signal == lit {
            color
        } else {
            Rgb::new(30, 30, 30)
        };
        mesh.push_cuboid(
            Vec3::new(-0.17, y - 0.13, -0.17),
            Vec3::new(0.17, y + 0.13, 0.17),
            [color; 6],
        );
    }
    mesh
}

/// A race gate across `ends`: two posts and a banner, the finish line's checkered.
fn gate_mesh((a, b): (Vec2, Vec2), finish: bool) -> Mesh {
    let mut mesh = Mesh::new().with_material(Material::DEFAULT.emissive(0.55));
    let color = Rgb::new(255, 186, 40);
    for post in [a, b] {
        mesh.push_cylinder(ground(post, 0.0), 0.35, 5.6, 6, color);
    }
    let axis = (b - a).normalized();
    let width = a.distance(b);
    let pieces: u32 = if finish { 10 } else { 1 };
    let piece = width / f64::from(pieces);
    for k in 0..pieces {
        let s = (f64::from(k) + 0.5) * piece;
        let banner = if !finish {
            color
        } else if k % 2 == 1 {
            Rgb::new(30, 30, 30)
        } else {
            Rgb::new(240, 240, 240)
        };
        push_turned_box(
            &mut mesh,
            a + axis * s,
            axis,
            Vec2::new(piece * 0.5, 0.2),
            (4.6, 5.5),
            banner,
            banner,
        );
    }
    mesh
}

/// A car body of `[length, width, height]`, its front along `+z`, painted white (the
/// instance's tint paints it): a lower body, a glass cabin with a painted roof, a dark grille.
fn car_body([length, width, height]: [f64; 3]) -> Mesh {
    let mut mesh = Mesh::new();
    let (hl, hw) = (length * 0.5, width * 0.5);
    let sill = 0.3;
    let waist = height.mul_add(0.36, sill);
    mesh.push_cuboid(
        Vec3::new(-hw, sill, -hl),
        Vec3::new(hw, waist, hl),
        [
            Rgb::WHITE,
            Rgb::WHITE,
            Rgb::WHITE,
            DARK,
            Rgb::WHITE,
            Rgb::WHITE,
        ],
    );
    let glass = Rgb::new(70, 84, 104);
    let van = height > 2.0;
    let (back, front) = if van {
        (-hl * 0.96, hl * 0.42)
    } else {
        (-hl * 0.55, hl * 0.22)
    };
    mesh.push_cuboid(
        Vec3::new(-hw * 0.88, waist, back),
        Vec3::new(hw * 0.88, height, front),
        [glass, glass, Rgb::WHITE, DARK, glass, glass],
    );
    mesh.push_cuboid(
        Vec3::new(-hw * 0.8, sill + 0.02, hl),
        Vec3::new(hw * 0.8, sill + 0.24, hl + 0.04),
        [DARK; 6],
    );
    mesh
}

/// A car body of `[length, width, height]` as one box (for afar), white like the body.
fn car_box([length, width, height]: [f64; 3]) -> Mesh {
    let (hl, hw) = (length * 0.5, width * 0.5);
    Mesh::cuboid(
        Vec3::new(-hw, 0.3, -hl),
        Vec3::new(hw, height * 0.85, hl),
        Rgb::WHITE,
    )
}

/// Head and tail lights of a body of `[length, width, height]`; brighter tails when braking.
fn car_lights([length, width, height]: [f64; 3], braking: bool) -> Mesh {
    let mut mesh = Mesh::new().with_material(Material::DEFAULT.emissive(0.9));
    let (hl, hw) = (length * 0.5, width * 0.5);
    let y = height.mul_add(0.36, 0.3) - 0.2;
    let tail = if braking {
        Rgb::new(255, 50, 40)
    } else {
        Rgb::new(150, 26, 24)
    };
    for side in [-1.0, 1.0] {
        let x = side * (hw - 0.32);
        mesh.push_cuboid(
            Vec3::new(x - 0.18, y - 0.08, hl - 0.02),
            Vec3::new(x + 0.18, y + 0.08, hl + 0.05),
            [Rgb::new(255, 244, 214); 6],
        );
        mesh.push_cuboid(
            Vec3::new(x - 0.18, y - 0.06, -hl - 0.05),
            Vec3::new(x + 0.18, y + 0.08, -hl + 0.02),
            [tail; 6],
        );
    }
    mesh
}

/// A wheel around `y` (instances turn its axle across the car).
fn wheel_mesh() -> Mesh {
    Mesh::cylinder(
        Vec3::new(0.0, -0.13, 0.0),
        WHEEL_RADIUS,
        0.26,
        8,
        Rgb::new(28, 28, 30),
    )
    .with_material(Material::DEFAULT.shading(Shading::Flat))
}

/// A lamp head's glow: a little larger than the head, unlit, so it shines at night.
fn lamp_head_mesh() -> Mesh {
    let mut mesh = Mesh::new().with_material(Material::DEFAULT.shading(Shading::Unlit));
    mesh.push_cuboid(
        Vec3::new(-0.2, LAMP_HEIGHT - 0.28, 1.08),
        Vec3::new(0.2, LAMP_HEIGHT - 0.04, 1.62),
        [Rgb::new(255, 240, 196); 6],
    );
    mesh
}

/// The player's twin white stripes along the roof and bonnet of a body of
/// `[length, width, height]`.
fn car_stripes([length, width, height]: [f64; 3]) -> Mesh {
    let mut mesh = Mesh::new().with_material(Material::DEFAULT.emissive(0.3));
    let (hl, hw) = (length * 0.5, width * 0.5);
    let waist = height.mul_add(0.36, 0.3);
    let van = height > 2.0;
    let (back, front) = if van {
        (-hl * 0.96, hl * 0.42)
    } else {
        (-hl * 0.55, hl * 0.22)
    };
    for x in [-0.22, 0.12] {
        let (x0, x1) = (hw * x, hw.mul_add(0.12, hw * x));
        // Roof.
        mesh.push_cuboid(
            Vec3::new(x0, height, back + 0.1),
            Vec3::new(x1, height + 0.02, front - 0.1),
            [Rgb::WHITE; 6],
        );
        // Bonnet and boot.
        mesh.push_cuboid(
            Vec3::new(x0, waist, front),
            Vec3::new(x1, waist + 0.02, hl - 0.05),
            [Rgb::WHITE; 6],
        );
        mesh.push_cuboid(
            Vec3::new(x0, waist, -hl + 0.05),
            Vec3::new(x1, waist + 0.02, back),
            [Rgb::WHITE; 6],
        );
    }
    mesh
}

/// A rival's roof beacon: a short glowing bar across the roof of a body of
/// `[length, width, height]`.
fn car_beacon([length, width, height]: [f64; 3]) -> Mesh {
    let mut mesh = Mesh::new().with_material(Material::DEFAULT.emissive(0.9));
    let (hl, hw) = (length * 0.5, width * 0.5);
    let z = if height > 2.0 { 0.0 } else { -hl * 0.15 };
    mesh.push_cuboid(
        Vec3::new(-hw * 0.45, height, z - 0.14),
        Vec3::new(hw * 0.45, height + 0.16, z + 0.14),
        [Rgb::new(110, 230, 255); 6],
    );
    mesh
}

/// Warm and cool window lights.
const LIT: [Rgb; 4] = [
    Rgb::new(255, 196, 96),
    Rgb::new(255, 220, 140),
    Rgb::new(150, 190, 255),
    Rgb::new(255, 168, 80),
];

/// The lit windows of `building` (the `number`th): on each floor's window band, runs of
/// windows about 2.6 m wide, each lit or dark by a fixed hash of the building, floor, wall and
/// window, as quads just in front of the walls; and the shopfronts, most of them lit. Into
/// `far`, the same light for the building's far mesh: each wall's shopfront band and floors as
/// one quad each, in their lit windows' average colour over the dark wall, weighted by the
/// share of the band they light.
fn push_windows(mesh: &mut Mesh, far: &mut Mesh, building: &Building, number: u64) {
    let style = usize::try_from(building.style).unwrap_or(0);
    let glass_tower = style % WALLS.len() == 7;
    let (min, max) = (building.footprint.min, building.footprint.max);
    let height = building.height.max(4.0);
    let storey = [3.1, 3.4, 3.7][style % 3];
    let floors = steps(3.4, storey, height - 0.5 - storey);
    let (spandrel, glass) = if glass_tower {
        (0.5, storey - 0.5)
    } else {
        (1.1, storey - 1.1)
    };
    // Each wall: where it starts, which way it runs (so its front faces out), its length.
    let walls = [
        (Vec2::new(max.x, max.z), Vec2::new(0.0, -1.0), max.z - min.z),
        (Vec2::new(min.x, min.z), Vec2::new(0.0, 1.0), max.z - min.z),
        (Vec2::new(min.x, max.z), Vec2::new(1.0, 0.0), max.x - min.x),
        (Vec2::new(max.x, min.z), Vec2::new(-1.0, 0.0), max.x - min.x),
    ];
    let seed = hash(number ^ 0x57_494E_444F_5753);
    let share = 0.25 + f64::from(u8::try_from(seed % 32).unwrap_or(0)) / 100.0;
    let color = LIT[usize::try_from(seed % 4).unwrap_or(0)];
    // What a far wall shows where its windows are dark: the far mesh's blend, in the dark.
    let wall_color = WALLS[style % WALLS.len()];
    let window_color = WINDOWS[(style / WALLS.len()) % WINDOWS.len()];
    let unlit = darken(mix(wall_color, window_color, glass / storey), 0.8);
    let top = f64::from(floors).mul_add(storey, 3.4);
    for (wall, &(start, along, length)) in walls.iter().enumerate() {
        let out = Vec2::new(-along.z, along.x) * 0.03;
        let wall_seed = hash(seed ^ wall as u64);
        // The shopfront: its windows between piers, most of them lit, dimmer than above.
        if !wall_seed.is_multiple_of(5) && height > 3.6 {
            push_shopfront(mesh, far, (start, along, length), wall_seed, color, unlit);
        }
        let far_out = Vec2::new(-along.z, along.x) * 0.08;
        // Lit area (m²) and colour times area of the floors.
        let mut floor_light = Light::default();
        let windows = steps(0.0, 2.6, length - 2.6);
        if windows == 0 {
            continue;
        }
        let pitch = length / f64::from(windows);
        for floor in 0..floors {
            let y = f64::from(floor).mul_add(storey, 3.4) + spandrel;
            let mut run: Option<u32> = None;
            for window in 0..=windows {
                let lit = window < windows && {
                    let bits = hash(wall_seed ^ (u64::from(floor) << 20) ^ u64::from(window));
                    f64::from(u16::try_from(bits & 0xFFFF).unwrap_or(0)) / 65536.0 < share
                };
                match (lit, run) {
                    (true, None) => run = Some(window),
                    (false, Some(first)) => {
                        let tint = mix(
                            color,
                            LIT[usize::try_from(hash(wall_seed ^ u64::from(floor)) % 4)
                                .unwrap_or(0)],
                            0.4,
                        );
                        let (from, to) = (
                            f64::from(first).mul_add(pitch, 0.35),
                            f64::from(window).mul_add(pitch, -0.35),
                        );
                        floor_light.add(tint, (to - from) * (glass - 0.4));
                        push_run(
                            mesh,
                            start + out,
                            along,
                            from,
                            to,
                            (y + 0.2, y + glass - 0.2),
                            tint,
                        );
                        run = None;
                    }
                    _ => {}
                }
            }
        }
        if floor_light.area > 0.0 {
            push_run(
                far,
                start + far_out,
                along,
                0.0,
                length,
                (3.4, top),
                floor_light.over(unlit, length * (top - 3.4)),
            );
        }
    }
}

/// The shopfront of the wall from `start` running along `along` for `length` metres: its
/// panes between piers, those lit by `wall_seed` in a dimmer `color`, and into `far` the band
/// as one quad in their average over `unlit`.
fn push_shopfront(
    mesh: &mut Mesh,
    far: &mut Mesh,
    (start, along, length): (Vec2, Vec2, f64),
    wall_seed: u64,
    color: Rgb,
    unlit: Rgb,
) {
    let out = Vec2::new(-along.z, along.x);
    let shop = mix(color, Rgb::new(120, 70, 20), 0.2);
    let panes = steps(0.0, 3.6, length - 3.6).max(1);
    let pitch = length / f64::from(panes);
    let mut light = Light::default();
    for pane in 0..panes {
        if !hash(wall_seed ^ 0x5348_4F50 ^ u64::from(pane)).is_multiple_of(4) {
            let from = f64::from(pane).mul_add(pitch, 0.45);
            light.add(shop, (pitch - 0.9) * 2.0);
            push_run(
                mesh,
                start + out * 0.03,
                along,
                from,
                from + pitch - 0.9,
                (1.0, 3.0),
                shop,
            );
        }
    }
    if light.area > 0.0 {
        push_run(
            far,
            start + out * 0.08,
            along,
            0.0,
            length,
            (1.0, 3.0),
            light.over(unlit, length * 2.0),
        );
    }
}

/// Lit windows summed over a band of wall: their area and their colours weighted by it.
#[derive(Debug, Clone, Copy, Default)]
struct Light {
    area: f64,
    sum: [f64; 3],
}

impl Light {
    /// Add `area` (m²) lit in `color`.
    fn add(&mut self, color: Rgb, area: f64) {
        self.area += area;
        for (sum, channel) in self.sum.iter_mut().zip([color.r, color.g, color.b]) {
            *sum = f64::from(channel).mul_add(area, *sum);
        }
    }

    /// The band of `band` m² as one colour: the lit windows' average over `unlit`, by the
    /// share of the band they cover.
    fn over(&self, unlit: Rgb, band: f64) -> Rgb {
        let share = (self.area / band.max(f64::EPSILON)).clamp(0.0, 1.0);
        let average = Rgb::new(
            to_channel(self.sum[0] / self.area),
            to_channel(self.sum[1] / self.area),
            to_channel(self.sum[2] / self.area),
        );
        mix(unlit, average, share)
    }
}

/// A lit rectangle on a wall from `start` running along `along`, between `from` and `to`
/// metres along it and the heights `y`, facing out (to the left of `along`, the way
/// `along.perp()` points).
fn push_run(
    mesh: &mut Mesh,
    start: Vec2,
    along: Vec2,
    from: f64,
    to: f64,
    y: (f64, f64),
    color: Rgb,
) {
    if to <= from || y.1 <= y.0 {
        return;
    }
    let (a, b) = (start + along * from, start + along * to);
    // Counter-clockwise seen from its left in the world.
    mesh.push_quad(
        [
            ground(b, y.0),
            ground(a, y.0),
            ground(a, y.1),
            ground(b, y.1),
        ],
        color,
    );
}

/// A billboard's gantry: two posts on the sidewalks either side of the road, a beam across the
/// top, and a dark backing behind the board (whose front is the board itself, drawn as a
/// world surface).
fn gantry_mesh(city: &City, site: &Site) -> Mesh {
    let mut mesh = Mesh::new();
    let (point, travel) = site.approach;
    let across = travel.perp();
    let (width, height) = board_size(site);
    let top = BOARD_BASE + height;
    let steel = Rgb::new(96, 100, 108);
    let back = Rgb::new(40, 42, 48);
    let reach = city.road_width.mul_add(0.5, 0.9);
    for sign in [-1.0, 1.0] {
        push_turned_box(
            &mut mesh,
            point + across * (sign * reach),
            travel,
            Vec2::new(0.18, 0.18),
            (0.0, top + 0.4),
            steel,
            steel,
        );
    }
    push_turned_box(
        &mut mesh,
        point + travel * 0.18,
        across,
        Vec2::new(reach + 0.2, 0.14),
        (top + 0.05, top + 0.4),
        steel,
        steel,
    );
    push_turned_box(
        &mut mesh,
        point + travel * 0.2,
        across,
        Vec2::new(width.mul_add(0.5, 0.15), 0.16),
        (BOARD_BASE - 0.15, top + 0.05),
        back,
        back,
    );
    mesh
}
