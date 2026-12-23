# City racer

`city_racer` is an original arcade racing game set in a procedural city: free
roam through traffic, or checkpoint races against AI rivals, with cars that hit
each other and the city around them. `game/` holds the deterministic core;
`racer/` is the terminal front end (the 3D view drawn with `raster3d`, the
cameras, the HUD and minimap, the menus and the keys), and `run.rs` runs it on
the BMUX runtime with raw input packets so key releases arrive:

```sh
cargo run --release -p bmux_tui_components --example city_racer \
  --features raster3d,plane,progress-bar,dialog,menu,bar-chart,sparkline
```

That build draws on the CPU, and refuses `--backend gpu`. `city_racer_gpu` is the
same game with the GPU to draw on. `--stats` prints, on leaving, what drew the
view:

```sh
cargo run --release -p bmux_raster3d_gpu --example city_racer_gpu -- \
  --backend gpu --stats
```

`--headless` runs the core alone with a scripted driver and reports what
happened and how long each step took; pass a step count to change the length
(`--headless 7200` for two simulated minutes). It honours `--seed`, `--free` or
`--race`, `--rivals` and `--laps`, and since it is part of the same example it
needs the same features. See
[the examples README](../README.md#city-racer) for the controls and flags.

## Looks and accessibility

The city can be drawn at four times of day, and the game has two accessibility
settings. Each is on the start screen (move to it with ↑ ↓, change it with ← →
or Enter) and is a flag; the time of day also has a key while driving:

| Setting | Start screen | Flag | Key |
| --- | --- | --- | --- |
| Time of day: day, dusk, night, rain, or a cycle blending day, dusk and night (a day every four minutes, dry) | Time | `--time day\|dusk\|night\|rain\|cycle` | T cycles them |
| High contrast: a stronger scene, white and yellow on black panels, every rival one vivid blue and all traffic one grey | Contrast | `--high-contrast` | |
| Reduced motion: no camera shake, no widening field of view, no speed lines, about a third of the particles | Motion | `--reduced-motion` | |

Whatever the palette, the player's car is orange with white roof stripes,
rivals are blues, purples and pinks with a glowing roof beacon, and traffic is
dull and grey-toned, so the three are told apart by shape and brightness as
well as hue.

## The front end

| Module | Owns |
| --- | --- |
| `racer/app.rs` | `Racer`: the screens, the fixed step from the presentation clock, keys, what each frame draws |
| `racer/scene3d.rs` | the city's meshes, the grid, cars, night lights, skid marks, sprites, billboards' surfaces, the sky |
| `racer/look.rs` | the time of day (sky, light, fog, what glows) and the accessibility settings |
| `racer/effects.rs` | particles (sparks, a flash, debris, smoke), skid marks and the camera shake, at the fixed step |
| `racer/boards.rs` | the billboards: where their gantries stand and the components they show |
| `racer/font.rs` | a 3 × 5 block font (and its double size) for headlines readable as pixels |
| `racer/camera.rs` | the chase, hood and orbit cameras, and the shake |
| `racer/hud.rs`, `racer/minimap.rs` | the HUD, its palettes, the menus and the minimap |
| `racer/keymap.rs` | every key, once, and the help |

## The game core

`game/` is plain Rust with no terminal or rendering code. The example's
`main.rs` includes it as a module, and `tests/city_racer_game.rs` includes the
same files with `#[path]`, as the other showcases share their scenes.

| Module | Owns |
| --- | --- |
| `mod.rs` | `World`: the city, the cars, traffic, the mode; `step`, events, `digest` |
| `math.rs` | `Vec2` and `Aabb` on the ground plane, angle helpers, segment crossing |
| `rng.rs` | `Rng` (`SplitMix64`) and `mix`, the only source of randomness |
| `city.rs` | city generation, surfaces, the lane system, signals, the spatial grid, race routes |
| `car.rs` | `CarSpec`, `Car`, `Controls`, and the `CarTransform` a renderer draws |
| `physics.rs` | the tyre model, integration, and the substepped simulation loop |
| `collision.rs` | oriented boxes, separating-axis contacts, the impulse solver, `Impact` events |
| `traffic.rs` | traffic agents (lane following, signals, gap keeping, recovery) and the spawner |
| `race.rs` | modes, checkpoint races, lap timing, the ghost, the racing line and rival drivers |
| `input.rs` | held keys from press, repeat and release events, and smoothed controls |

### Coordinates and time

The world is a ground plane: `x` points east and `z` points north, in metres.
Angles turn from `+x` toward `+z` (counter-clockwise seen from above), so
heading 0 faces east and a quarter turn toward `+z` is a left turn; positive yaw
rate turns the same way. A right-handed renderer with `y` up places a ground
point at `(x, 0, −z)` (`racer::camera::ground`): at `(x, 0, z)` it would draw
the mirror image, left turns going right and traffic keeping left.
`World::step` advances one fixed step of `DT` (1/60 s) with the player's
`Controls`; a renderer interpolates between steps if it draws faster.

### Determinism

The same seed and the same per-step controls always reach the same
`World::digest` (a hash of every car's position, heading, velocity, yaw rate,
steering and damage; every traffic agent's lane, plan and behaviour; and the
race's phase, progress, lap times, best laps, finishes, rivals and ghost):

- every random choice comes from an `Rng` seeded from the world seed (the city
  has its own seed in `CityConfig::seed`);
- transcendentals and square roots go through `libm`, and `f64::mul_add` (which
  is correctly rounded on every platform) is used for fused expressions;
- collections are vectors and `BTreeMap`s, cars stay sorted by id, and sorts
  break ties by index;
- nothing reads a clock: input holds are measured in ticks.

`tests/city_racer_game.rs` replays a scripted run twice, checks a clone taken
mid-run continues identically, and checks that another seed diverges.

### The city

`City::generate` lays out `blocks_x` by `blocks_z` blocks (8 by 8 by default) on
a street grid. Each street has `lanes_per_direction` lanes each way
(right-hand traffic); a block is ringed by a sidewalk (surface `Kerb`) and holds
either buildings on lots (one to three columns and one or two rows of lots,
some left empty, set back from the sidewalk, taller toward the centre) or a
park of trees (surface `Grass`). Lamps stand on every sidewalk, away from the
corners, and barriers close the city's edge. `City::surface_at` answers from
the grid arithmetic alone.

Every static collision box (buildings, lamp posts, tree trunks, barriers) is
an `Obstacle`. A uniform `SpatialGrid` (24 m cells) indexes obstacles, roads
and lanes, so the solver and the AI only look at what is near.

Lanes form a directed network. Each road has one lane per direction and lane
number (0 at the kerb); each intersection joins arriving lanes to leaving ones
with junction lanes: straight on (into the same lane or a neighbouring one), a
right turn from the kerbside lane and a left turn from the innermost lane, as
quadratic Béziers. At the city's corners a lane with no permitted movement may
make any available one, so every lane leads somewhere and every lane can be
reached from every other (a test checks both).

Signals are a fixed cycle per intersection: each arriving direction gets its
own green, then amber, then an all-red clearance before the next, with a
per-intersection offset. Only one approach is ever open, so junction lanes from
different approaches never conflict.

`City::race_route` picks a rectangle of blocks from a seed and lays gates along
its perimeter: one across the middle of each road and a diagonal one across
each corner. Gate 0 is the start and finish line.

### Cars and physics

A car is a rigid box with a bicycle tyre model. Each axle carries its share of
the weight; its tyres push sideways in proportion to the slip angle up to a
peak (`slip_peak`), then hold at `grip × load`, so pushing past the peak slides
the car. The rear axle is driven (the drive force is the smaller of
`engine_force` and `power / speed`) and both axles brake. Longitudinal and
lateral force share each axle's budget through a friction ellipse that keeps
some side grip at full wheelspin. The handbrake locks the rear wheels and cuts
their grip, which starts drifts and handbrake turns; the rear axle has a little
more grip than the front (`rear_grip`) so the car understeers before it spins.
Steering lock falls with speed and the wheels turn at a finite rate. Drag,
rolling resistance and engine braking slow the car; the surface scales grip
and rolling resistance (road, then kerb, then grass); damage takes up to 35%
of the power and 15% of the grip. Holding the brake from a standstill selects
reverse (in `input.rs`; the physics takes an explicit `reverse` flag so AI
drivers choose).

The sports car reaches 100 km/h in about 7.5 s and tops out near 46 m/s
(165 km/h); it stops from 100 km/h in about 40 m on road.

### Collisions

`physics::simulate` splits each step into substeps so that no car moves more
than 0.25 m per substep (at most eight), so a car far above top speed that
hits a 0.4 m lamp post squarely, or with a good part of its front, stops
against it instead of passing through. A corner that clips the post by less
than a substep's travel is resolved sideways, as a glancing contact: the car is
nudged aside and keeps most of its speed, with no `Impact`. After each substep
`collision::resolve` gathers contacts: cars against cars by sweep and prune
along `x`, cars against the obstacles the grid returns. The separating-axis
test gives the contact normal and depth; the contact point is the incident
box's deepest corner, or the middle of its edge clipped to the reference face
when an edge lies flat against it.

The solver runs six iterations of sequential impulses per substep: a normal
impulse that stops the approach with restitution (0.3 between cars, 0.2 against
walls), then a Coulomb friction impulse, both applied through the contact
point, so an off-centre hit spins the struck car. A positional correction then
removes most of the remaining overlap. Each car and target pair that exchanged
a meaningful impulse during a step becomes one `Impact` (car, target, point,
normal, total impulse, closing speed) for sparks, sounds, damage and the AI.

Six iterations make a soft arcade solver, not a stacking one: a long row of
cars pushed bumper to bumper (ten at full throttle between two walls) settles
with some pairs overlapping by more than 0.1 m. Nothing gains energy and every
value stays finite, but a renderer will show those cars slightly inside each
other.

### Traffic

Each traffic agent follows its lane and the next two lanes it has picked
(seeded random choices; lane changes through junctions are made rarer). It
steers by pure pursuit toward a point ahead on that path and drives toward a
target speed: the lane's limit, lowered before a slower lane (turns), before a
stop line whose signal is amber or red (unless it is too close to stop and
commits), and behind any car in the corridor ahead. While waiting at a stop
line it keeps its pursuit point in its own lane so it waits straight.

After a knock it stops for a moment, then picks up the nearest lane facing its
way and crawls back onto it; if it wants to move but cannot for 2.5 s it backs
out. The spawner keeps `TrafficConfig::count` cars (40 by default) between
`spawn_min` and `spawn_max` of the player, placed on road lanes clear of other
cars, and removes cars beyond `despawn_distance` (or long stuck out of sight).

### Races

In race mode the rivals and the player line up behind gate 0 and wait out a
countdown. Gates must be crossed in order and in their direction; a gate
crossed out of turn raises `RaceEvent::WrongCheckpoint` and does not count.
The first lap is timed from the start signal, later ones from line to line.
Each racer keeps its lap times and best lap; the player's best lap is kept as a
`Ghost` (positions and headings every three ticks) that `Race::ghost_at`
interpolates. Recording stops once the current lap is slower than the best one
(it cannot replace the ghost) and in any case after ten minutes, so a car
parked mid-lap does not grow it without bound. `Race::standings` orders finishers by finishing time and the
rest by gates passed and closeness to the next gate.

Rivals follow a racing line built from the route: straight down the middle,
then wide into each corner, through a Bézier arc that stays clear of the inside
kerb, and wide out. The line is resampled every 2 m and each point gets a
speed from its curvature, with braking zones worked backward, scaled by the
rival's skill. A rival that closes on a slower car moves to whichever side of
it is clear and on the road, passes, and returns to the line; one that makes
no progress for two seconds backs out and tries the other side. Finished rivals
cruise on instead of stopping on the line.

### Input

A racing game needs held keys. With the kitty keyboard protocol and event
types, a key is held from its press to its release. `TerminalGuard` already
requests event types (`REPORT_EVENT_TYPES`), and `bmux_tui`'s raw reader decodes
them: a press arrives as `RawInputPacket::Event(Event::Key(..))`, a repeat or
release as `RawInputPacket::Key { stroke, kind }`. The runtime's ordinary
stream (`bmux_tui_runtime::TerminalInput`, which the showcases' `run.rs` uses)
converts packets with `RawInputPacket::into_event`, which turns repeats into
presses and drops releases. The front end therefore reads raw packets
(`ManagedTerminalInput::start_raw_packets` on Unix) and maps them to
`KeyPhase::Press`, `Repeat` and `Release`.

Without release events, each press (an auto-repeat arrives as another press)
holds the key for a window: longer after the first press, to cover the delay
before auto-repeat starts, then just longer than the repeat interval.
`HeldKeys` starts in this mode and switches to exact holds the first time it
sees a release (of any key: the front end calls `InputState::expect_releases`
for the release of a menu key such as the Enter that started the race). In that
mode a key stays held until its release arrives, and
a terminal does not send releases while it is unfocused, so the front end calls
`InputState::release_all` on focus loss (`Event::Focus(FocusEvent::Lost)`;
`run.rs` turns on the terminal's focus reports, `CSI ? 1004 h`), on
pause and on suspend. `InputState::controls` ramps steering and pedals toward
their targets (returning to centre faster than turning in) and engages reverse
when the brake is held at a standstill.

### What a renderer reads

- `World::city()`: blocks, buildings (footprint, height, style), trees, lamps,
  roads, lanes (for markings), intersections, `City::signal` for each approach,
  `City::surface_at`, and the race route;
- `World::cars()`: `Car::transform()` gives position, heading, size, wheel
  angle, speed, drift angle (for skid marks and smoke), brake and reversing
  lights and damage, with a stable id for interpolation;
- `World::race()`: phase, countdown, standings, lap times, and the ghost;
- `World::events()`: this step's impacts, race events, and traffic spawns and
  removals.

### Cost

The headless run (a race with 5 rivals and 40 traffic cars for one simulated
minute) steps in about 15 to 20 µs on average, with a 99th percentile under
0.1 ms and rare steps up to about 0.25 ms,
on an Apple M-series laptop in release mode: well under the 1 ms budget for the
core and the 16.7 ms of a 60 Hz frame.
