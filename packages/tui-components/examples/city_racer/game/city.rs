//! The procedural city: a street grid generated from a seed.
//!
//! Streets run east-west and north-south on a regular grid. Between them lie blocks: each has a
//! sidewalk ring (with its kerb) and either buildings on lots (footprints and heights drawn
//! from the seed, taller toward the centre) or a park with trees. Street lamps stand along
//! every sidewalk; barriers close the city's edge. Every road has lanes in both directions
//! (right-hand traffic), and every intersection joins them with turn lanes, giving the lane
//! graph traffic drives on. Intersections run a deterministic signal cycle that gives each
//! approach its own green. A uniform grid indexes obstacles, roads and lanes for nearby
//! queries, and [`City::race_route`] lays checkpoint loops along the roads.

use std::collections::BTreeMap;

use super::collision::{Ground, Obb};
use super::math::{Aabb, Vec2, cell_of, floor_to_u32, index_u32, index_usize};
use super::rng::{Rng, mix};

/// How a city is generated.
#[derive(Debug, Clone, PartialEq)]
pub struct CityConfig {
    /// Seed for every random choice.
    pub seed: u64,
    /// Blocks along `x`.
    pub blocks_x: u32,
    /// Blocks along `z`.
    pub blocks_z: u32,
    /// A block's side from kerb to kerb (m).
    pub block_size: f64,
    /// Lanes in each direction.
    pub lanes_per_direction: u32,
    /// Lane width (m).
    pub lane_width: f64,
    /// Sidewalk width (m).
    pub sidewalk_width: f64,
    /// Chance a block is a park.
    pub park_chance: f64,
    /// Distance between street lamps (m).
    pub lamp_spacing: f64,
    /// Traffic speed limit on roads (m/s).
    pub speed_limit: f64,
    /// Speed through turns (m/s).
    pub turn_speed: f64,
}

impl Default for CityConfig {
    fn default() -> Self {
        Self {
            seed: 1,
            blocks_x: 8,
            blocks_z: 8,
            block_size: 72.0,
            lanes_per_direction: 2,
            lane_width: 3.5,
            sidewalk_width: 3.0,
            park_chance: 0.15,
            lamp_spacing: 24.0,
            speed_limit: 13.0,
            turn_speed: 6.5,
        }
    }
}

/// A compass direction of travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Dir {
    /// `+x`.
    East,
    /// `+z`.
    North,
    /// `-x`.
    West,
    /// `-z`.
    South,
}

impl Dir {
    /// All four, counter-clockwise from east.
    pub const ALL: [Self; 4] = [Self::East, Self::North, Self::West, Self::South];

    /// The unit vector.
    pub const fn vec(self) -> Vec2 {
        match self {
            Self::East => Vec2::new(1.0, 0.0),
            Self::North => Vec2::new(0.0, 1.0),
            Self::West => Vec2::new(-1.0, 0.0),
            Self::South => Vec2::new(0.0, -1.0),
        }
    }

    /// A quarter turn left.
    pub const fn left(self) -> Self {
        match self {
            Self::East => Self::North,
            Self::North => Self::West,
            Self::West => Self::South,
            Self::South => Self::East,
        }
    }

    /// A quarter turn right.
    pub const fn right(self) -> Self {
        match self {
            Self::East => Self::South,
            Self::North => Self::East,
            Self::West => Self::North,
            Self::South => Self::West,
        }
    }

    /// The opposite direction.
    pub const fn opposite(self) -> Self {
        self.left().left()
    }

    /// Index into per-direction arrays.
    pub const fn index(self) -> usize {
        match self {
            Self::East => 0,
            Self::North => 1,
            Self::West => 2,
            Self::South => 3,
        }
    }
}

/// What the ground is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Surface {
    /// Asphalt.
    Road,
    /// Sidewalk and kerb.
    Kerb,
    /// Grass: parks, lawns between buildings, and outside the city.
    Grass,
}

impl Surface {
    /// Grip multiplier.
    pub const fn grip(self) -> f64 {
        match self {
            Self::Road => 1.0,
            Self::Kerb => 0.85,
            Self::Grass => 0.55,
        }
    }

    /// Rolling resistance multiplier.
    pub const fn rolling(self) -> f64 {
        match self {
            Self::Road => 1.0,
            Self::Kerb => 2.0,
            Self::Grass => 12.0,
        }
    }
}

/// What fills a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    /// Buildings on lots.
    Buildings,
    /// A park with trees.
    Park,
}

/// The land between four streets.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    /// Column.
    pub i: u32,
    /// Row.
    pub j: u32,
    /// From kerb to kerb (sidewalk included).
    pub area: Aabb,
    /// Inside the sidewalk.
    pub lot: Aabb,
    /// Contents.
    pub kind: BlockKind,
}

/// A building: a box on a footprint.
#[derive(Debug, Clone, PartialEq)]
pub struct Building {
    /// Footprint.
    pub footprint: Aabb,
    /// Height (m).
    pub height: f64,
    /// Its block.
    pub block: u32,
    /// A style choice for the renderer (facade, colour).
    pub style: u32,
}

/// A park tree.
#[derive(Debug, Clone, PartialEq)]
pub struct Tree {
    /// Trunk position.
    pub pos: Vec2,
    /// Trunk radius (m).
    pub trunk_radius: f64,
    /// Crown radius (m).
    pub crown_radius: f64,
    /// Height (m).
    pub height: f64,
}

/// A street lamp on a sidewalk.
#[derive(Debug, Clone, PartialEq)]
pub struct Lamp {
    /// Post position.
    pub pos: Vec2,
    /// Unit vector toward the road it lights.
    pub facing: Vec2,
    /// Height (m).
    pub height: f64,
}

/// What a static obstacle is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObstacleKind {
    /// Building `n`.
    Building(u32),
    /// Lamp `n`.
    Lamp(u32),
    /// Tree `n` (its trunk).
    Tree(u32),
    /// The city's edge.
    Barrier,
}

/// A static collision box.
#[derive(Debug, Clone, PartialEq)]
pub struct Obstacle {
    /// Shape.
    pub shape: Obb,
    /// What it is.
    pub kind: ObstacleKind,
    /// Height (m), for rendering.
    pub height: f64,
}

/// Where streets cross.
#[derive(Debug, Clone, PartialEq)]
pub struct Intersection {
    /// Column.
    pub i: u32,
    /// Row.
    pub j: u32,
    /// Centre.
    pub center: Vec2,
    /// The road leaving toward each direction (by [`Dir::index`]).
    pub roads: [Option<u32>; 4],
    /// Directions traffic arrives travelling, in signal order.
    pub approaches: Vec<Dir>,
    /// Ticks the signal cycle is shifted by.
    pub signal_offset: u64,
}

/// A street between two neighbouring intersections.
#[derive(Debug, Clone, PartialEq)]
pub struct Road {
    /// The west or south intersection.
    pub a: u32,
    /// The east or north intersection.
    pub b: u32,
    /// The direction from `a` to `b` (east or north).
    pub dir: Dir,
    /// Centre line start, at the edge of `a`'s box.
    pub start: Vec2,
    /// Centre line end, at the edge of `b`'s box.
    pub end: Vec2,
    /// Half the road width (m).
    pub half_width: f64,
}

impl Road {
    /// The asphalt between the two intersection boxes.
    pub fn area(&self) -> Aabb {
        let side = self.dir.left().vec() * self.half_width;
        Aabb::of_points(&[
            self.start + side,
            self.start - side,
            self.end + side,
            self.end - side,
        ])
    }
}

/// A lane's centre line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LaneShape {
    /// Straight from `a` to `b`.
    Line {
        /// Start.
        a: Vec2,
        /// End.
        b: Vec2,
    },
    /// A quadratic Bézier from `a` to `b` pulled toward `c`.
    Curve {
        /// Start.
        a: Vec2,
        /// Control point.
        c: Vec2,
        /// End.
        b: Vec2,
    },
}

/// How a junction lane leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Turn {
    /// Straight on (possibly into the neighbouring lane).
    Straight,
    /// Left.
    Left,
    /// Right.
    Right,
}

/// Where a lane is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneKind {
    /// Along a road; `index` 0 is the kerbside lane.
    Road {
        /// The road.
        road: u32,
        /// Lane number from the kerb.
        index: u32,
        /// The intersection it ends at (its stop line).
        ends_at: u32,
    },
    /// Through an intersection.
    Junction {
        /// The intersection.
        intersection: u32,
        /// The movement.
        turn: Turn,
    },
}

/// A segment of the lane graph.
#[derive(Debug, Clone, PartialEq)]
pub struct Lane {
    /// Centre line.
    pub shape: LaneShape,
    /// Length along the centre line (m).
    pub length: f64,
    /// Travel direction where it starts.
    pub dir_in: Dir,
    /// Travel direction where it ends.
    pub dir_out: Dir,
    /// Road lane or junction lane.
    pub kind: LaneKind,
    /// Lanes it continues into.
    pub next: Vec<u32>,
    /// Lanes that continue into it.
    pub prev: Vec<u32>,
    /// Target speed (m/s).
    pub speed_limit: f64,
}

impl Lane {
    fn new(shape: LaneShape, dir_in: Dir, dir_out: Dir, kind: LaneKind, speed_limit: f64) -> Self {
        let mut lane = Self {
            shape,
            length: 0.0,
            dir_in,
            dir_out,
            kind,
            next: Vec::new(),
            prev: Vec::new(),
            speed_limit,
        };
        lane.length = match shape {
            LaneShape::Line { a, b } => a.distance(b),
            LaneShape::Curve { .. } => {
                let mut length = 0.0;
                let mut previous = lane.at_t(0.0);
                for step in 1..=24 {
                    let point = lane.at_t(f64::from(step) / 24.0);
                    length += previous.distance(point);
                    previous = point;
                }
                length
            }
        };
        lane
    }

    fn at_t(&self, t: f64) -> Vec2 {
        match self.shape {
            LaneShape::Line { a, b } => a.lerp(b, t),
            LaneShape::Curve { a, c, b } => {
                let u = 1.0 - t;
                a * (u * u) + c * (2.0 * u * t) + b * (t * t)
            }
        }
    }

    /// The centre line point `s` metres from the start (clamped to the lane).
    pub fn point(&self, s: f64) -> Vec2 {
        self.at_t(self.t_of(s))
    }

    /// The unit travel direction `s` metres from the start.
    pub fn tangent(&self, s: f64) -> Vec2 {
        let t = self.t_of(s);
        match self.shape {
            LaneShape::Line { a, b } => (b - a).normalized(),
            LaneShape::Curve { a, c, b } => ((c - a) * (1.0 - t) + (b - c) * t).normalized(),
        }
    }

    fn t_of(&self, s: f64) -> f64 {
        if self.length > 0.0 {
            (s / self.length).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// The distance along the lane nearest `point`, refined from `hint`.
    pub fn project(&self, point: Vec2, hint: f64) -> f64 {
        let mut s = hint.clamp(0.0, self.length);
        for _ in 0..3 {
            let step = (point - self.point(s)).dot(self.tangent(s));
            s = (s + step).clamp(0.0, self.length);
            if step.abs() < 1e-3 {
                break;
            }
        }
        s
    }

    /// The signed distance of `point` left of the lane at `s`.
    pub fn lateral(&self, point: Vec2, s: f64) -> f64 {
        (point - self.point(s)).dot(self.tangent(s).perp())
    }

    /// The intersection whose stop line ends this lane, for a road lane.
    pub const fn stop_at(&self) -> Option<u32> {
        match self.kind {
            LaneKind::Road { ends_at, .. } => Some(ends_at),
            LaneKind::Junction { .. } => None,
        }
    }

    /// The lane's bounding rectangle.
    pub fn bounds(&self) -> Aabb {
        match self.shape {
            LaneShape::Line { a, b } => Aabb::of_points(&[a, b]),
            LaneShape::Curve { a, c, b } => Aabb::of_points(&[a, c, b]),
        }
    }
}

/// A traffic signal's aspect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Go.
    Green,
    /// Stop if you can.
    Amber,
    /// Stop.
    Red,
}

/// Ticks of green per approach.
pub const SIGNAL_GREEN_TICKS: u64 = 180;
/// Ticks of amber after green.
pub const SIGNAL_AMBER_TICKS: u64 = 40;
/// Ticks of all-red clearance before the next approach.
pub const SIGNAL_CLEAR_TICKS: u64 = 90;
const SIGNAL_PHASE_TICKS: u64 = SIGNAL_GREEN_TICKS + SIGNAL_AMBER_TICKS + SIGNAL_CLEAR_TICKS;

/// A race gate across a road.
#[derive(Debug, Clone, PartialEq)]
pub struct Checkpoint {
    /// Gate centre.
    pub pos: Vec2,
    /// Unit direction racers must cross it in.
    pub dir: Vec2,
    /// Half the gate's width (m).
    pub half_width: f64,
    /// Travel direction arriving.
    pub dir_in: Dir,
    /// Travel direction leaving (differs at corners).
    pub dir_out: Dir,
}

impl Checkpoint {
    /// The gate's two ends.
    pub fn gate(&self) -> (Vec2, Vec2) {
        let side = self.dir.perp() * self.half_width;
        (self.pos - side, self.pos + side)
    }

    /// Whether this checkpoint sits at a corner.
    pub fn is_corner(&self) -> bool {
        self.dir_in != self.dir_out
    }
}

/// A closed checkpoint loop along roads; checkpoint 0 is the start and finish line.
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    /// Gates in order.
    pub checkpoints: Vec<Checkpoint>,
    /// The intersections it passes, in order.
    pub intersections: Vec<u32>,
}

/// A uniform grid over the city for nearby queries.
#[derive(Debug, Clone, PartialEq)]
pub struct SpatialGrid {
    origin: Vec2,
    cell: f64,
    columns: u32,
    rows: u32,
    obstacles: Vec<Vec<u32>>,
    roads: Vec<Vec<u32>>,
    lanes: Vec<Vec<u32>>,
}

impl SpatialGrid {
    fn new(bounds: Aabb, cell: f64) -> Self {
        let columns = floor_to_u32(bounds.width() / cell, 4096) + 1;
        let rows = floor_to_u32(bounds.depth() / cell, 4096) + 1;
        let count = index_usize(columns * rows);
        Self {
            origin: bounds.min,
            cell,
            columns,
            rows,
            obstacles: vec![Vec::new(); count],
            roads: vec![Vec::new(); count],
            lanes: vec![Vec::new(); count],
        }
    }

    fn cells(&self, area: Aabb) -> impl Iterator<Item = usize> + '_ {
        let i0 = cell_of(area.min.x, self.origin.x, self.cell, self.columns);
        let i1 = cell_of(area.max.x, self.origin.x, self.cell, self.columns);
        let j0 = cell_of(area.min.z, self.origin.z, self.cell, self.rows);
        let j1 = cell_of(area.max.z, self.origin.z, self.cell, self.rows);
        (j0..=j1).flat_map(move |j| (i0..=i1).map(move |i| index_usize(j * self.columns + i)))
    }

    fn insert(cells: &mut [Vec<u32>], indices: Vec<usize>, item: u32) {
        for index in indices {
            cells[index].push(item);
        }
    }

    fn query(&self, which: &[Vec<u32>], area: Aabb, out: &mut Vec<u32>) {
        out.clear();
        for cell in self.cells(area) {
            out.extend_from_slice(&which[cell]);
        }
        out.sort_unstable();
        out.dedup();
    }

    /// Obstacles whose bounds may overlap `area`.
    pub fn obstacles(&self, area: Aabb, out: &mut Vec<u32>) {
        self.query(&self.obstacles, area, out);
    }

    /// Roads whose area may overlap `area`.
    pub fn roads(&self, area: Aabb, out: &mut Vec<u32>) {
        self.query(&self.roads, area, out);
    }

    /// Lanes whose bounds may overlap `area`.
    pub fn lanes(&self, area: Aabb, out: &mut Vec<u32>) {
        self.query(&self.lanes, area, out);
    }
}

/// The generated city.
#[derive(Debug, Clone, PartialEq)]
pub struct City {
    /// How it was generated.
    pub config: CityConfig,
    /// Blocks, row by row.
    pub blocks: Vec<Block>,
    /// Buildings.
    pub buildings: Vec<Building>,
    /// Park trees.
    pub trees: Vec<Tree>,
    /// Street lamps.
    pub lamps: Vec<Lamp>,
    /// Every static collision box (buildings, lamps, tree trunks, barriers).
    pub obstacles: Vec<Obstacle>,
    /// Intersections, row by row.
    pub intersections: Vec<Intersection>,
    /// Roads.
    pub roads: Vec<Road>,
    /// The lane graph.
    pub lanes: Vec<Lane>,
    /// Nearby queries.
    pub grid: SpatialGrid,
    /// The drivable area inside the barriers.
    pub bounds: Aabb,
    /// Width of every road (m).
    pub road_width: f64,
    /// Distance between neighbouring street centre lines (m).
    pub pitch: f64,
}

impl City {
    /// Generate the city `config` describes.
    pub fn generate(config: &CityConfig) -> Self {
        let blocks_x = config.blocks_x.max(1);
        let blocks_z = config.blocks_z.max(1);
        let lanes = config.lanes_per_direction.max(1);
        let road_width = 2.0 * f64::from(lanes) * config.lane_width;
        let pitch = config.block_size + road_width;
        let half_road = road_width * 0.5;
        let bounds = Aabb::new(
            Vec2::new(-half_road, -half_road),
            Vec2::new(
                f64::from(blocks_x).mul_add(pitch, half_road),
                f64::from(blocks_z).mul_add(pitch, half_road),
            ),
        );
        let mut city = Self {
            config: CityConfig {
                blocks_x,
                blocks_z,
                lanes_per_direction: lanes,
                ..config.clone()
            },
            blocks: Vec::new(),
            buildings: Vec::new(),
            trees: Vec::new(),
            lamps: Vec::new(),
            obstacles: Vec::new(),
            intersections: Vec::new(),
            roads: Vec::new(),
            lanes: Vec::new(),
            grid: SpatialGrid::new(bounds.inflate(8.0), 24.0),
            bounds,
            road_width,
            pitch,
        };
        let mut rng = Rng::new(mix(config.seed ^ 0xC17E));
        city.build_streets();
        city.build_blocks(&mut rng);
        city.build_obstacles();
        city.build_lanes();
        city.index();
        city
    }

    /// The intersection at column `i`, row `j`.
    pub const fn intersection_id(&self, i: u32, j: u32) -> u32 {
        j * (self.config.blocks_x + 1) + i
    }

    fn build_streets(&mut self) {
        let (bx, bz) = (self.config.blocks_x, self.config.blocks_z);
        let half_road = self.road_width * 0.5;
        for j in 0..=bz {
            for i in 0..=bx {
                let id = self.intersection_id(i, j);
                self.intersections.push(Intersection {
                    i,
                    j,
                    center: Vec2::new(f64::from(i) * self.pitch, f64::from(j) * self.pitch),
                    roads: [None; 4],
                    approaches: Vec::new(),
                    signal_offset: mix(self.config.seed ^ u64::from(id)) % (SIGNAL_PHASE_TICKS * 4),
                });
            }
        }
        for j in 0..=bz {
            for i in 0..=bx {
                let a = self.intersection_id(i, j);
                for (dir, neighbour) in [
                    (Dir::East, (i < bx).then(|| self.intersection_id(i + 1, j))),
                    (Dir::North, (j < bz).then(|| self.intersection_id(i, j + 1))),
                ] {
                    let Some(b) = neighbour else { continue };
                    let id = index_u32(self.roads.len());
                    let step = dir.vec() * half_road;
                    self.roads.push(Road {
                        a,
                        b,
                        dir,
                        start: self.intersections[index_usize(a)].center + step,
                        end: self.intersections[index_usize(b)].center - step,
                        half_width: half_road,
                    });
                    self.intersections[index_usize(a)].roads[dir.index()] = Some(id);
                    self.intersections[index_usize(b)].roads[dir.opposite().index()] = Some(id);
                }
            }
        }
        for intersection in &mut self.intersections {
            // Traffic arriving travelling `dir` comes from the road on the opposite side.
            intersection.approaches = Dir::ALL
                .into_iter()
                .filter(|dir| intersection.roads[dir.opposite().index()].is_some())
                .collect();
        }
    }

    fn build_blocks(&mut self, rng: &mut Rng) {
        let half_road = self.road_width * 0.5;
        let center = self.bounds.center();
        let reach = self.bounds.half().length();
        for j in 0..self.config.blocks_z {
            for i in 0..self.config.blocks_x {
                let min = Vec2::new(
                    f64::from(i).mul_add(self.pitch, half_road),
                    f64::from(j).mul_add(self.pitch, half_road),
                );
                let area = Aabb::new(
                    min,
                    min + Vec2::new(self.config.block_size, self.config.block_size),
                );
                let lot = area.inflate(-self.config.sidewalk_width);
                let kind = if rng.chance(self.config.park_chance) {
                    BlockKind::Park
                } else {
                    BlockKind::Buildings
                };
                let block = index_u32(self.blocks.len());
                self.blocks.push(Block {
                    i,
                    j,
                    area,
                    lot,
                    kind,
                });
                let centrality = 1.0 - (area.center().distance(center) / reach).min(1.0);
                match kind {
                    BlockKind::Buildings => self.build_buildings(rng, block, lot, centrality),
                    BlockKind::Park => self.plant_trees(rng, lot),
                }
                self.place_lamps(area);
            }
        }
    }

    fn build_buildings(&mut self, rng: &mut Rng, block: u32, lot: Aabb, centrality: f64) {
        let lot = lot.inflate(-1.0);
        let columns = 1 + rng.below(3);
        let rows = 1 + rng.below(2);
        let cuts = |rng: &mut Rng, count: u32, low: f64, high: f64| {
            let mut cuts = vec![low];
            for k in 1..count {
                let base = f64::from(k) / f64::from(count);
                let jitter = rng.range(-0.08, 0.08) / f64::from(count);
                cuts.push((high - low).mul_add(base + jitter, low));
            }
            cuts.push(high);
            cuts
        };
        let xs = cuts(rng, columns, lot.min.x, lot.max.x);
        let zs = cuts(rng, rows, lot.min.z, lot.max.z);
        for row in zs.windows(2) {
            for column in xs.windows(2) {
                if rng.chance(0.12) {
                    continue;
                }
                let inset = |rng: &mut Rng| rng.range(0.8, 3.0);
                let footprint = Aabb::new(
                    Vec2::new(column[0] + inset(rng), row[0] + inset(rng)),
                    Vec2::new(column[1] - inset(rng), row[1] - inset(rng)),
                );
                if footprint.width() < 6.0 || footprint.depth() < 6.0 {
                    continue;
                }
                let height =
                    (rng.range(8.0, 26.0) * 2.4f64.mul_add(centrality * centrality, 1.0)).min(90.0);
                let style = rng.below(8);
                self.buildings.push(Building {
                    footprint,
                    height,
                    block,
                    style,
                });
            }
        }
    }

    fn plant_trees(&mut self, rng: &mut Rng, lot: Aabb) {
        let area = lot.inflate(-2.0);
        let wanted = floor_to_u32(area.width() * area.depth() / 140.0, 64);
        let start = self.trees.len();
        for _ in 0..wanted * 4 {
            if index_u32(self.trees.len() - start) >= wanted {
                break;
            }
            let pos = Vec2::new(
                rng.range(area.min.x, area.max.x),
                rng.range(area.min.z, area.max.z),
            );
            if self.trees[start..]
                .iter()
                .any(|tree| tree.pos.distance(pos) < 6.0)
            {
                continue;
            }
            self.trees.push(Tree {
                pos,
                trunk_radius: rng.range(0.25, 0.4),
                crown_radius: rng.range(1.8, 3.2),
                height: rng.range(5.0, 9.0),
            });
        }
    }

    fn place_lamps(&mut self, area: Aabb) {
        let inset = 0.7;
        let corners = [
            (
                Vec2::new(area.min.x, area.min.z),
                Vec2::new(area.max.x, area.min.z),
                Dir::South,
            ),
            (
                Vec2::new(area.max.x, area.min.z),
                Vec2::new(area.max.x, area.max.z),
                Dir::East,
            ),
            (
                Vec2::new(area.max.x, area.max.z),
                Vec2::new(area.min.x, area.max.z),
                Dir::North,
            ),
            (
                Vec2::new(area.min.x, area.max.z),
                Vec2::new(area.min.x, area.min.z),
                Dir::West,
            ),
        ];
        for (from, to, outward) in corners {
            let length = from.distance(to);
            let usable = length - 12.0;
            if usable <= 0.0 {
                continue;
            }
            let count = floor_to_u32(usable / self.config.lamp_spacing, 64) + 1;
            let gap = if count > 1 {
                usable / f64::from(count - 1)
            } else {
                0.0
            };
            let along = (to - from).normalized();
            for k in 0..count {
                let offset = if count > 1 {
                    gap.mul_add(f64::from(k), 6.0)
                } else {
                    length * 0.5
                };
                let pos = from + along * offset - outward.vec() * inset;
                self.lamps.push(Lamp {
                    pos,
                    facing: outward.vec(),
                    height: 6.5,
                });
            }
        }
    }

    fn build_obstacles(&mut self) {
        for (index, building) in self.buildings.iter().enumerate() {
            self.obstacles.push(Obstacle {
                shape: Obb::aligned(building.footprint),
                kind: ObstacleKind::Building(index_u32(index)),
                height: building.height,
            });
        }
        for (index, lamp) in self.lamps.iter().enumerate() {
            self.obstacles.push(Obstacle {
                shape: Obb::aligned(Aabb::around(lamp.pos, Vec2::new(0.2, 0.2))),
                kind: ObstacleKind::Lamp(index_u32(index)),
                height: lamp.height,
            });
        }
        for (index, tree) in self.trees.iter().enumerate() {
            let r = tree.trunk_radius;
            self.obstacles.push(Obstacle {
                shape: Obb::aligned(Aabb::around(tree.pos, Vec2::new(r, r))),
                kind: ObstacleKind::Tree(index_u32(index)),
                height: tree.height,
            });
        }
        let outer = self.bounds.inflate(1.0);
        let thick = 1.0;
        for wall in [
            Aabb::new(
                Vec2::new(outer.min.x - thick, outer.min.z - thick),
                Vec2::new(outer.max.x + thick, outer.min.z),
            ),
            Aabb::new(
                Vec2::new(outer.min.x - thick, outer.max.z),
                Vec2::new(outer.max.x + thick, outer.max.z + thick),
            ),
            Aabb::new(
                Vec2::new(outer.min.x - thick, outer.min.z),
                Vec2::new(outer.min.x, outer.max.z),
            ),
            Aabb::new(
                Vec2::new(outer.max.x, outer.min.z),
                Vec2::new(outer.max.x + thick, outer.max.z),
            ),
        ] {
            self.obstacles.push(Obstacle {
                shape: Obb::aligned(wall),
                kind: ObstacleKind::Barrier,
                height: 1.2,
            });
        }
    }

    /// The offset (m) right of a road's centre line for lane `index` (0 at the kerb).
    pub fn lane_offset(&self, index: u32) -> f64 {
        let lanes = f64::from(self.config.lanes_per_direction);
        (lanes - f64::from(index) - 0.5) * self.config.lane_width
    }

    fn build_lanes(&mut self) {
        let lanes = self.config.lanes_per_direction;
        let half_road = self.road_width * 0.5;
        // (intersection, travel dir, lane index) -> lane, for lanes ending and starting there.
        let mut arriving: BTreeMap<(u32, Dir, u32), u32> = BTreeMap::new();
        let mut leaving: BTreeMap<(u32, Dir, u32), u32> = BTreeMap::new();
        for (road_index, road) in self.roads.clone().iter().enumerate() {
            for (from, to, dir) in [
                (road.a, road.b, road.dir),
                (road.b, road.a, road.dir.opposite()),
            ] {
                let from_center = self.intersections[index_usize(from)].center;
                let to_center = self.intersections[index_usize(to)].center;
                let right = dir.right().vec();
                for index in 0..lanes {
                    let offset = right * self.lane_offset(index);
                    let shape = LaneShape::Line {
                        a: from_center + dir.vec() * half_road + offset,
                        b: to_center - dir.vec() * half_road + offset,
                    };
                    let kind = LaneKind::Road {
                        road: index_u32(road_index),
                        index,
                        ends_at: to,
                    };
                    let id = index_u32(self.lanes.len());
                    self.lanes
                        .push(Lane::new(shape, dir, dir, kind, self.config.speed_limit));
                    arriving.insert((to, dir, index), id);
                    leaving.insert((from, dir, index), id);
                }
            }
        }
        for (&(intersection, dir_in, index), &incoming) in &arriving {
            let movements = self.movements(intersection, dir_in, index);
            for (turn, dir_out, out_index) in movements {
                let Some(&outgoing) = leaving.get(&(intersection, dir_out, out_index)) else {
                    continue;
                };
                let a = self.lane_end(incoming);
                let b = self.lane_start(outgoing);
                let shape = if turn == Turn::Straight {
                    LaneShape::Line { a, b }
                } else {
                    let c = if matches!(dir_in, Dir::East | Dir::West) {
                        Vec2::new(b.x, a.z)
                    } else {
                        Vec2::new(a.x, b.z)
                    };
                    LaneShape::Curve { a, c, b }
                };
                let speed = if turn == Turn::Straight {
                    self.config.speed_limit
                } else {
                    self.config.turn_speed
                };
                let id = index_u32(self.lanes.len());
                self.lanes.push(Lane::new(
                    shape,
                    dir_in,
                    dir_out,
                    LaneKind::Junction { intersection, turn },
                    speed,
                ));
                self.lanes[index_usize(incoming)].next.push(id);
                self.lanes[index_usize(id)].prev.push(incoming);
                self.lanes[index_usize(id)].next.push(outgoing);
                self.lanes[index_usize(outgoing)].prev.push(id);
            }
        }
    }

    fn lane_end(&self, lane: u32) -> Vec2 {
        match self.lanes[index_usize(lane)].shape {
            LaneShape::Line { b, .. } | LaneShape::Curve { b, .. } => b,
        }
    }

    fn lane_start(&self, lane: u32) -> Vec2 {
        match self.lanes[index_usize(lane)].shape {
            LaneShape::Line { a, .. } | LaneShape::Curve { a, .. } => a,
        }
    }

    /// The movements lane `index` arriving at `intersection` travelling `dir_in` may make:
    /// the kerbside lane turns right, the innermost lane turns left, every lane goes straight
    /// (into its own or a neighbouring lane). A lane left with no movement (at the city's
    /// corners) may make any available one.
    fn movements(&self, intersection: u32, dir_in: Dir, index: u32) -> Vec<(Turn, Dir, u32)> {
        let lanes = self.config.lanes_per_direction;
        let roads = self.intersections[index_usize(intersection)].roads;
        let has = |dir: Dir| roads[dir.index()].is_some();
        let mut movements = Vec::new();
        if has(dir_in) {
            for out in index.saturating_sub(1)..=(index + 1).min(lanes - 1) {
                movements.push((Turn::Straight, dir_in, out));
            }
        }
        if index == 0 && has(dir_in.right()) {
            movements.push((Turn::Right, dir_in.right(), 0));
        }
        if index == lanes - 1 && has(dir_in.left()) {
            movements.push((Turn::Left, dir_in.left(), lanes - 1));
        }
        if movements.is_empty() {
            if has(dir_in.right()) {
                movements.push((Turn::Right, dir_in.right(), index));
            }
            if has(dir_in.left()) {
                movements.push((Turn::Left, dir_in.left(), index));
            }
        }
        movements
    }

    fn index(&mut self) {
        let mut grid = std::mem::replace(&mut self.grid, SpatialGrid::new(Aabb::default(), 1.0));
        for (index, obstacle) in self.obstacles.iter().enumerate() {
            let cells = grid.cells(obstacle.shape.aabb()).collect();
            SpatialGrid::insert(&mut grid.obstacles, cells, index_u32(index));
        }
        for (index, road) in self.roads.iter().enumerate() {
            let cells = grid.cells(road.area()).collect();
            SpatialGrid::insert(&mut grid.roads, cells, index_u32(index));
        }
        for (index, lane) in self.lanes.iter().enumerate() {
            let cells = grid.cells(lane.bounds().inflate(0.5)).collect();
            SpatialGrid::insert(&mut grid.lanes, cells, index_u32(index));
        }
        self.grid = grid;
    }

    /// The surface at `point`.
    pub fn surface_at(&self, point: Vec2) -> Surface {
        if !self.bounds.contains(point) {
            return Surface::Grass;
        }
        let half_road = self.road_width * 0.5;
        let along = |value: f64| {
            let shifted = value + half_road;
            libm::floor(shifted / self.pitch).mul_add(-self.pitch, shifted)
        };
        let (rx, rz) = (along(point.x), along(point.z));
        if rx < self.road_width || rz < self.road_width {
            return Surface::Road;
        }
        let edge = (rx - self.road_width)
            .min(self.pitch - rx)
            .min(rz - self.road_width)
            .min(self.pitch - rz);
        if edge < self.config.sidewalk_width {
            Surface::Kerb
        } else {
            Surface::Grass
        }
    }

    /// The signal shown to traffic arriving at `intersection` travelling `dir` at `tick`.
    pub fn signal(&self, intersection: u32, dir: Dir, tick: u64) -> Signal {
        let crossing = &self.intersections[index_usize(intersection)];
        let phases = crossing.approaches.len() as u64;
        if phases == 0 {
            return Signal::Red;
        }
        let position = (tick + crossing.signal_offset) % (phases * SIGNAL_PHASE_TICKS);
        let phase = position / SIGNAL_PHASE_TICKS;
        let within = position % SIGNAL_PHASE_TICKS;
        let active = crossing.approaches.get(usize::try_from(phase).unwrap_or(0));
        if active != Some(&dir) || within >= SIGNAL_GREEN_TICKS + SIGNAL_AMBER_TICKS {
            Signal::Red
        } else if within >= SIGNAL_GREEN_TICKS {
            Signal::Amber
        } else {
            Signal::Green
        }
    }

    /// The lane nearest `point` (within `reach`) travelling roughly along `heading`, with the
    /// distance along it: for recovering onto the road.
    pub fn nearest_lane(
        &self,
        point: Vec2,
        heading: Vec2,
        reach: f64,
        scratch: &mut Vec<u32>,
    ) -> Option<(u32, f64)> {
        self.grid
            .lanes(Aabb::around(point, Vec2::new(reach, reach)), scratch);
        let mut best: Option<(f64, u32, f64)> = None;
        for &id in scratch.iter() {
            let lane = &self.lanes[index_usize(id)];
            let s = lane.project(point, lane.length * 0.5);
            let s = lane.project(point, s);
            let distance = lane.point(s).distance(point);
            let alignment = lane.tangent(s).dot(heading);
            if distance > reach || alignment < 0.3 {
                continue;
            }
            // Prefer road lanes over junction lanes, then closeness and alignment.
            let junction = if matches!(lane.kind, LaneKind::Junction { .. }) {
                4.0
            } else {
                0.0
            };
            let score = (1.0 - alignment).mul_add(6.0, distance + junction);
            if best.is_none_or(|(current, _, _)| score < current) {
                best = Some((score, id, s));
            }
        }
        best.map(|(_, id, s)| (id, s))
    }

    /// A checkpoint loop around a rectangle of blocks chosen by `seed`: gates at each road's
    /// middle and across each corner.
    pub fn race_route(&self, seed: u64) -> Route {
        let mut rng = Rng::new(mix(seed ^ 0x7A3E));
        let (bx, bz) = (self.config.blocks_x, self.config.blocks_z);
        let width = if bx >= 2 {
            2 + rng.below((bx - 1).min(3))
        } else {
            1
        };
        let depth = if bz >= 2 {
            2 + rng.below((bz - 1).min(2))
        } else {
            1
        };
        let i0 = rng.below(bx - width + 1);
        let j0 = rng.below(bz - depth + 1);
        let (i1, j1) = (i0 + width, j0 + depth);
        let mut corners = [(i0, j0), (i1, j0), (i1, j1), (i0, j1)];
        if rng.chance(0.5) {
            corners.reverse();
        }
        let mut path = Vec::new();
        for k in 0..corners.len() {
            let (from, to) = (corners[k], corners[(k + 1) % corners.len()]);
            let (mut i, mut j) = from;
            while (i, j) != to {
                path.push(self.intersection_id(i, j));
                i = step_toward(i, to.0);
                j = step_toward(j, to.1);
            }
        }
        let half_road = self.road_width * 0.5;
        let mut checkpoints = Vec::new();
        for k in 0..path.len() {
            let here = &self.intersections[index_usize(path[k])];
            let there = &self.intersections[index_usize(path[(k + 1) % path.len()])];
            let after = &self.intersections[index_usize(path[(k + 2) % path.len()])];
            let dir = dir_between(here.center, there.center);
            checkpoints.push(Checkpoint {
                pos: here.center.lerp(there.center, 0.5),
                dir: dir.vec(),
                half_width: half_road + 1.0,
                dir_in: dir,
                dir_out: dir,
            });
            let dir_out = dir_between(there.center, after.center);
            if dir_out != dir {
                checkpoints.push(Checkpoint {
                    pos: there.center,
                    dir: (dir.vec() + dir_out.vec()).normalized(),
                    half_width: half_road * 1.45,
                    dir_in: dir,
                    dir_out,
                });
            }
        }
        Route {
            checkpoints,
            intersections: path,
        }
    }
}

fn step_toward(value: u32, target: u32) -> u32 {
    match value.cmp(&target) {
        std::cmp::Ordering::Less => value + 1,
        std::cmp::Ordering::Greater => value - 1,
        std::cmp::Ordering::Equal => value,
    }
}

fn dir_between(from: Vec2, to: Vec2) -> Dir {
    let delta = to - from;
    if delta.x.abs() >= delta.z.abs() {
        if delta.x >= 0.0 { Dir::East } else { Dir::West }
    } else if delta.z >= 0.0 {
        Dir::North
    } else {
        Dir::South
    }
}

impl Ground for City {
    fn surface_at(&self, point: Vec2) -> Surface {
        Self::surface_at(self, point)
    }

    fn obstacles_near(&self, area: Aabb, out: &mut Vec<u32>) {
        self.grid.obstacles(area, out);
    }

    fn obstacle(&self, index: u32) -> &Obstacle {
        &self.obstacles[index_usize(index)]
    }
}
