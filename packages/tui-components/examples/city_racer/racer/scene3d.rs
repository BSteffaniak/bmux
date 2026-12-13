//! The city in 3D: meshes built once from the game's `City` (roads with markings, kerbs,
//! buildings with window bands, parks, trees, lamps, barriers, signals), car meshes per body
//! and paint, and the frame drawn through `raster3d` into a reused buffer.
//!
//! Static geometry is baked per block, building, road and intersection, and trees, lamps and
//! signals are instances of shared meshes; every static item is bucketed once in a
//! `UniformGrid`, and a frame submits only what the grid finds in front of the camera within
//! the fog, nearest first; buildings and roads far enough that their detail would be a few
//! pixels draw simpler meshes. Cars are instances of one body mesh per body size, tinted by their paint, with
//! steered wheels and lights. The sky is a gradient from the horizon (the fog colour) up.

use bmux_color::Rgb;
use bmux_tui::geometry::Size;
use bmux_tui::image::ImagePayload;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::Style;
use bmux_tui_components::raster3d::{
    ColorHold, DirectionalLight, Environment, Fog, FrameBuffer, Instance, Material, Mesh,
    PaintOptions, RasterStats, Rasterizer, Shading, Transform, UniformGrid, View,
};
use bmux_tui_components::world::{Camera, Vec3};

use super::camera::{Pose, ground};
use crate::game::car::{CarId, Role};
use crate::game::city::{Building, City, Dir, ObstacleKind, Route, Signal};
use crate::game::math::Vec2;

/// Fog starts (m).
pub const FOG_START: f64 = 70.0;
/// Everything is sky from here (m).
pub const FOG_END: f64 = 230.0;
/// The sky at the horizon, and the fog.
pub const HORIZON: Rgb = Rgb::new(190, 205, 222);
/// The sky overhead.
pub const ZENITH: Rgb = Rgb::new(84, 128, 192);
/// Cars farther than this (m) are drawn without wheels and lights (at two pixels per cell; a
/// denser view moves this and [`CAR_BOX_DISTANCE`] out as it does [`FAR_DISTANCE`]).
const CAR_DETAIL_DISTANCE: f64 = 80.0;
/// Cars farther than this (m) are drawn as one box of their size and paint.
const CAR_BOX_DISTANCE: f64 = 130.0;
/// Static items whose centre is farther than this (m) may draw their far mesh: buildings as
/// plain boxes in the blend of their wall and window colours, roads without markings. Here the
/// fog already hides 40% of the colour. A denser view moves the threshold out to where a storey
/// is [`FAR_STOREY_PIXELS`] tall (see [`far_distance`]).
const FAR_DISTANCE: f64 = FOG_START + (FOG_END - FOG_START) * 0.4;
/// The lowest storey a building has (m).
const STOREY: f64 = 3.1;
/// How many pixels tall a storey may be at most where its window bands are left out.
const FAR_STOREY_PIXELS: f64 = 3.0;
/// Bucket size of the static grid (m).
const GRID_CELL: f64 = 24.0;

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

/// The light, the fog and the sky.
#[must_use]
pub const fn environment() -> Environment {
    Environment {
        sky: HORIZON,
        light: DirectionalLight {
            direction: Vec3::new(-0.42, -0.82, -0.38),
            color: Rgb::new(255, 250, 240),
        },
        ambient: 0.42,
        fog: Fog::Linear {
            start: FOG_START,
            end: FOG_END,
        },
    }
}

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

/// A static item of the grid: a mesh (and a simpler one for afar), where it stands, and
/// whether it carries signals.
#[derive(Debug, Clone)]
struct Static {
    mesh: usize,
    far: Option<usize>,
    instance: Instance,
    center: Vec3,
    signals: Option<u32>,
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
    /// The rasterizer's counters.
    pub raster: RasterStats,
}

/// The 3D scene: meshes, the grid, and the reused buffers.
pub struct Scene3d {
    meshes: Vec<Mesh>,
    statics: Vec<Static>,
    grid: UniformGrid,
    ground: Mesh,
    signal_pole: Mesh,
    signal_heads: [Mesh; 3],
    intersections: Vec<(Vec2, Vec<Dir>)>,
    half_road: f64,
    models: Vec<CarModel>,
    wheel: Mesh,
    gates: Vec<Mesh>,
    raster: Rasterizer,
    frame: FrameBuffer,
    visible: Vec<u32>,
    order: Vec<(f64, u32)>,
    horizon: f64,
    counts: FrameCounts,
    /// The same frame at a pixel presenter's density, when one was drawn.
    pixels: PixelFrame,
    /// What each cell showed last, for [`PaintOptions`]' hold.
    hold: ColorHold,
}

/// A frame drawn at more than two pixels per cell, shown as an image by a pixel presenter.
#[derive(Debug, Clone, Default)]
struct PixelFrame {
    frame: FrameBuffer,
    horizon: f64,
    counts: FrameCounts,
}

impl Scene3d {
    /// Build the meshes of `city` (and the gates of `route`) and bucket them.
    #[must_use]
    pub fn new(city: &City, route: Option<&Route>) -> Self {
        let (meshes, statics) = build_statics(city);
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
                Vec3::new(bounds.min.x, -0.03, bounds.max.z),
                Vec3::new(bounds.max.x, -0.03, bounds.max.z),
                Vec3::new(bounds.max.x, -0.03, bounds.min.z),
                Vec3::new(bounds.min.x, -0.03, bounds.min.z),
            ],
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
            intersections: city
                .intersections
                .iter()
                .map(|crossing| (crossing.center, crossing.approaches.clone()))
                .collect(),
            half_road: city.road_width * 0.5,
            models: Vec::new(),
            wheel: wheel_mesh(),
            gates,
            raster: Rasterizer::new(),
            frame: FrameBuffer::new(),
            visible: Vec::new(),
            order: Vec::new(),
            horizon: 0.0,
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

    /// Draw a frame of `cells` seen by `camera`: the city (signals as at `tick`), `cars` and
    /// `extras`, two pixels per cell for half-block cells. A camera without a view
    /// (degenerate) leaves the sky.
    pub fn render(
        &mut self,
        city: &City,
        tick: u64,
        cells: Size,
        camera: &Camera,
        cars: &[CarDraw],
        extras: Extras,
    ) {
        self.render_at(city, tick, cells, [1, 2], camera, cars, extras);
    }

    /// Draw the same frame at `density` pixels per cell into the pixel frame, which
    /// [`Self::image`] shows: what a pixel presenter shows over the cells of [`Self::render`].
    #[allow(clippy::too_many_arguments)] // The frame's inputs, as `render` takes them.
    pub fn render_pixels(
        &mut self,
        city: &City,
        tick: u64,
        cells: Size,
        density: [u16; 2],
        camera: &Camera,
        cars: &[CarDraw],
        extras: Extras,
    ) {
        // Draw through the same code into the other buffer: swap it in, draw, swap it back.
        std::mem::swap(&mut self.frame, &mut self.pixels.frame);
        let (horizon, counts) = (self.horizon, self.counts);
        self.render_at(city, tick, cells, density, camera, cars, extras);
        self.pixels.horizon = std::mem::replace(&mut self.horizon, horizon);
        self.pixels.counts = std::mem::replace(&mut self.counts, counts);
        std::mem::swap(&mut self.frame, &mut self.pixels.frame);
    }

    /// The pixel frame as an image (its sky the gradient the cells paint).
    #[must_use]
    pub fn image(&self) -> ImagePayload {
        let frame = &self.pixels.frame;
        let horizon = self.pixels.horizon;
        let pixels = f64::from(frame.pixels().height.max(1));
        frame.image_payload_with(|row| Some(sky(horizon, f64::from(row), pixels)))
    }

    #[allow(clippy::too_many_arguments)] // The frame's inputs and its density.
    fn render_at(
        &mut self,
        city: &City,
        tick: u64,
        cells: Size,
        density: [u16; 2],
        camera: &Camera,
        cars: &[CarDraw],
        extras: Extras,
    ) {
        let environment = environment();
        let Some(view) = View::with_density(camera, cells, 2.0, density) else {
            let pixels = Size::new(
                cells.width.saturating_mul(density[0]),
                cells.height.saturating_mul(density[1]),
            );
            self.frame.resize_pixels(pixels);
            self.frame.clear(HORIZON);
            self.horizon = f64::from(pixels.height);
            self.counts = FrameCounts::default();
            return;
        };
        self.raster.begin(&mut self.frame, &view, &environment);
        self.grid.query(&view, FOG_END, &mut self.visible);
        let eye = camera.eye;
        self.order.clear();
        self.order.extend(self.visible.iter().map(|&id| {
            let center = self.statics[index(id)].center;
            ((center - eye).length(), id)
        }));
        // Near to far, so hidden pixels fail the depth test before they are shaded.
        self.order
            .sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let far_from = far_distance(&view);
        let mut far = 0;
        for position in 0..self.order.len() {
            let (distance, id) = self.order[position];
            let item = &self.statics[index(id)];
            let mesh = item
                .far
                .filter(|_| distance > far_from)
                .unwrap_or(item.mesh);
            far += usize::from(mesh != item.mesh);
            self.raster.draw(
                &mut self.frame,
                &view,
                &environment,
                &self.meshes[mesh],
                &item.instance,
            );
            if let Some(crossing) = item.signals {
                self.draw_signals(city, crossing, tick, &view, &environment);
            }
        }
        for car in cars {
            // Past the fog's end a car would be all fog colour against the sky's gradient.
            if (ground(car.pose.pos, 0.0) - eye).length() < FOG_END {
                self.draw_car(car, eye, far_from / FAR_DISTANCE, &view, &environment);
            }
        }
        if let Some(ghost) = extras.ghost {
            self.draw_ghost(ghost, &view, &environment);
        }
        if let Some(gate) = extras.next_gate.and_then(|gate| self.gates.get(gate)) {
            self.raster.draw(
                &mut self.frame,
                &view,
                &environment,
                gate,
                &Instance::IDENTITY,
            );
        }
        self.submit_billboards(&view, &environment);
        // The ground last: everything above it has already claimed its pixels.
        self.raster.draw(
            &mut self.frame,
            &view,
            &environment,
            &self.ground,
            &Instance::IDENTITY,
        );
        self.raster.finish(&mut self.frame, &environment);
        let flat = camera.target - camera.eye;
        let flat = Vec3::new(flat.x, 0.0, flat.z);
        self.horizon = flat
            .normalized()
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
            );
        self.counts = FrameCounts {
            statics: self.visible.len(),
            far,
            cars: cars.len(),
            raster: self.raster.stats(),
        };
    }

    /// The hook for billboards (signs, screens, menus standing in the street; the `raster3d`
    /// R2 phase): they will be submitted here, into the same depth buffer after the opaque
    /// scene and before the fog, so buildings and cars hide them and they hide what is behind.
    /// Nothing is drawn here yet.
    #[allow(clippy::unused_self)] // The hook keeps the shape billboards will need.
    const fn submit_billboards(&self, view: &View, environment: &Environment) {
        let _ = (view, environment);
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
        });
        self.models.len() - 1
    }

    /// Draw `car` seen from `eye`, its detail thresholds `detail` times their distances.
    fn draw_car(
        &mut self,
        car: &CarDraw,
        eye: Vec3,
        detail: f64,
        view: &View,
        environment: &Environment,
    ) {
        let model = self.model(car.size);
        let yaw = std::f64::consts::FRAC_PI_2 - car.pose.heading;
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
        let paint = darken(paint_of(car.role, car.paint), damage * 0.6);
        let instance = Instance::new(body).tinted(paint);
        let models = &self.models[model];
        let distance = (ground(car.pose.pos, 0.0) - eye).length();
        let mesh = if distance > CAR_BOX_DISTANCE * detail {
            &models.far
        } else {
            &models.body
        };
        self.raster
            .draw(&mut self.frame, view, environment, mesh, &instance);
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
        let [length, width, _] = car.size;
        let forward = Vec2::from_angle(car.pose.heading);
        let right = -forward.perp();
        for (side, end) in [(1.0, 1.0), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
            let pos = car.pose.pos
                + forward * (end * length * 0.32)
                + right * (side * width.mul_add(0.5, -0.12));
            let steer = if end > 0.0 { car.wheel_angle } else { 0.0 };
            let wheel = Transform::at(ground(pos, WHEEL_RADIUS))
                .rotated(yaw - steer, 0.0, std::f64::consts::FRAC_PI_2)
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

    fn draw_ghost(&mut self, ghost: Pose, view: &View, environment: &Environment) {
        let model = self.model(GHOST_SIZE);
        let yaw = std::f64::consts::FRAC_PI_2 - ghost.heading;
        let instance = Instance::new(Transform::at(ground(ghost.pos, 0.0)).yawed(yaw).affine())
            .tinted(Rgb::new(170, 200, 255));
        self.raster.draw(
            &mut self.frame,
            view,
            environment,
            &self.models[model].body,
            &instance,
        );
    }

    /// Paint the last frame with its top-left cell at local `(x, y)`: half blocks, two pixels
    /// per cell, the sky a gradient from the horizon up, under `options`; with a `hold`
    /// threshold, a cell whose pixels moved less than that keeps what it showed (see
    /// [`ColorHold`]).
    pub fn paint(
        &mut self,
        cx: &mut PaintCx<'_, '_>,
        x: i32,
        y: i64,
        options: PaintOptions,
        hold: u8,
    ) {
        let cells = self.frame.cells();
        if self.hold.threshold() != hold {
            self.hold = ColorHold::new(hold);
        }
        self.hold.resize(cells);
        let pixels = f64::from(self.frame.pixels().height.max(1));
        for row in 0..cells.height {
            let (upper_y, lower_y) = (row * 2, row * 2 + 1);
            let sky_upper = sky(self.horizon, f64::from(upper_y), pixels);
            let sky_lower = sky(self.horizon, f64::from(lower_y), pixels);
            for column in 0..cells.width {
                let pixel = |py: u16, sky: Rgb| {
                    if self.frame.depth(column, py).is_some() {
                        self.frame.pixel(column, py).unwrap_or(sky)
                    } else {
                        sky
                    }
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
    }
}

/// Every static item of `city`: baked blocks, roads, intersections and barriers, and instanced
/// trees and lamps, with the meshes they draw.
fn build_statics(city: &City) -> (Vec<Mesh>, Vec<Static>) {
    let mut meshes = Vec::new();
    let mut statics = Vec::new();
    let mut add = |meshes: &mut Vec<Mesh>, mesh: Mesh, far: Option<Mesh>, signals: Option<u32>| {
        if mesh.triangles().is_empty() {
            return;
        }
        let center = mesh
            .bounding_sphere()
            .map_or(Vec3::ZERO, |(center, _)| center);
        let far = far.map(|far| {
            meshes.push(far);
            meshes.len() - 1
        });
        statics.push(Static {
            mesh: meshes.len(),
            far,
            instance: Instance::IDENTITY,
            center,
            signals,
        });
        meshes.push(mesh);
    };

    for block in &city.blocks {
        add(&mut meshes, block_mesh(city, block), None, None);
    }
    // Each building on its own, so whether it is drawn from afar depends on its own distance,
    // not on the middle of its block.
    for building in &city.buildings {
        let (mut near, mut far) = (Mesh::new(), Mesh::new());
        push_building(&mut near, building);
        push_building_far(&mut far, building);
        add(&mut meshes, near, Some(far), None);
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
        add(&mut meshes, road_mesh(city, road), Some(far), None);
    }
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
                add(&mut meshes, std::mem::take(&mut barriers), None, None);
            }
        }
    }
    add(&mut meshes, barriers, None, None);

    push_instanced(city, &mut meshes, &mut statics);
    (meshes, statics)
}

/// Trees and lamps: instances of shared meshes.
fn push_instanced(city: &City, meshes: &mut Vec<Mesh>, statics: &mut Vec<Static>) {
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
        });
    }
    for item in &city.lamps {
        let yaw = libm::atan2(item.facing.x, item.facing.z);
        let instance = Instance::new(
            Transform::at(ground(item.pos, 0.0))
                .yawed(yaw)
                .scaled(Vec3::new(1.0, item.height / LAMP_HEIGHT, 1.0))
                .affine(),
        );
        statics.push(Static {
            mesh: lamp,
            far: None,
            instance,
            center: ground(item.pos, item.height * 0.5),
            signals: None,
        });
    }
}

/// How far ahead the horizon is sampled (m).
const FAR_HORIZON: f64 = 10_000.0;
/// The ghost's body (the sports car's).
const GHOST_SIZE: [f64; 3] = [4.4, 1.9, 1.3];
/// The lamp mesh's own height (m); instances scale it.
const LAMP_HEIGHT: f64 = 6.0;
/// Wheel radius (m).
const WHEEL_RADIUS: f64 = 0.34;

/// How far (m) a static item's centre must be from the camera of `view` for its far mesh: past
/// [`FAR_DISTANCE`], and past where a storey is [`FAR_STOREY_PIXELS`] tall, so a denser view (a
/// larger terminal, a pixel presenter's image) keeps window bands as far as they show.
fn far_distance(view: &View) -> f64 {
    FAR_DISTANCE.max(STOREY * view.lens().fy / FAR_STOREY_PIXELS)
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

/// The sky at pixel row `y`: the horizon colour at and below the horizon, toward the zenith
/// colour over most of the rows above it.
fn sky(horizon: f64, y: f64, pixels: f64) -> Rgb {
    let t = ((horizon - y) / (pixels * 0.8)).clamp(0.0, 1.0);
    mix(HORIZON, ZENITH, t)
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

/// A car's paint.
#[must_use]
pub fn paint_of(role: Role, paint: u32) -> Rgb {
    const RIVALS: [Rgb; 6] = [
        Rgb::new(60, 120, 225),
        Rgb::new(235, 200, 50),
        Rgb::new(150, 75, 205),
        Rgb::new(40, 175, 95),
        Rgb::new(232, 232, 236),
        Rgb::new(225, 65, 125),
    ];
    const TRAFFIC: [Rgb; 8] = [
        Rgb::new(172, 172, 178),
        Rgb::new(92, 98, 112),
        Rgb::new(150, 44, 44),
        Rgb::new(62, 82, 124),
        Rgb::new(204, 198, 182),
        Rgb::new(112, 122, 92),
        Rgb::new(46, 46, 52),
        Rgb::new(142, 122, 98),
    ];
    let pick = |len: usize| usize::try_from(paint).unwrap_or(0) % len;
    match role {
        Role::Player => Rgb::new(240, 96, 36),
        Role::Rival(_) => RIVALS[pick(RIVALS.len())],
        Role::Traffic => TRAFFIC[pick(TRAFFIC.len())],
    }
}

/// The six face colours of a box whose sides are `side`, top `top` and bottom dark.
const fn faces(side: Rgb, top: Rgb) -> [Rgb; 6] {
    [side, side, top, DARK, side, side]
}

/// A flat strip on the ground from `a` to `b`, `half_width` to each side, at height `y`, facing
/// up.
fn strip(mesh: &mut Mesh, a: Vec2, b: Vec2, half_width: f64, y: f64, color: Rgb) {
    let side = (b - a).normalized().perp() * half_width;
    let corners = [a + side, b + side, b - side, a - side].map(|point| ground(point, y));
    mesh.push_quad(corners, color);
}

/// The four walls of an axis-aligned box between heights `y0` and `y1`.
fn push_walls(mesh: &mut Mesh, min: Vec2, max: Vec2, y0: f64, y1: f64, color: Rgb) {
    let corner = |x: bool, y: bool, z: bool| {
        Vec3::new(
            if x { max.x } else { min.x },
            if y { y1 } else { y0 },
            if z { max.z } else { min.z },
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
    let across = axis.perp();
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
    mesh.push_cuboid(
        Vec3::new(area.min.x, -0.05, area.min.z),
        Vec3::new(area.max.x, 0.15, area.max.z),
        faces(KERB_SIDE, KERB_TOP),
    );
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
        mesh.push_cuboid(
            Vec3::new(middle.x - half.x, height, middle.z - half.z),
            Vec3::new(middle.x + half.x, height + 3.0, middle.z + half.z),
            faces(Rgb::new(130, 132, 136), Rgb::new(110, 112, 116)),
        );
    }
}

/// A building seen from afar: one box of its footprint and height (and its plant room), its
/// walls the blend of wall and window colours its bands show from near.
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
        mesh.push_cuboid(
            Vec3::new(middle.x - half.x, height, middle.z - half.z),
            Vec3::new(middle.x + half.x, height + 3.0, middle.z + half.z),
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
