//! The game around the core: screens (start, driving, paused, results), the fixed 60 Hz
//! simulation accumulated from the presentation clock, held keys, the cameras, and what each
//! frame paints.
//!
//! Time comes only from the instants the runtime hands in (`frame`, `handle`, `key`), so a test
//! with a fixed clock replays a game exactly. Each frame adds the time since the last one to an
//! accumulator (in sixtieths of a nanosecond, so 60 Hz steps are exact) and runs a step per
//! sixtieth of a second, at most a quarter of a second's worth per frame; the frame is drawn
//! that fraction of the way from the previous step to the last, so motion is smooth at any
//! frame rate.

use std::time::{Duration, Instant};

use bmux_keyboard::KeyStroke;
use bmux_keyboard::csi_u::KeyEventKind;
use bmux_tui::event::{Event, FocusEvent};
use bmux_tui::geometry::Rect;
use bmux_tui::image::ImageKey;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::action_row::ActionButton;
use bmux_tui_components::menu::MenuItem;
use bmux_tui_components::raster3d::{FrameBuffer, PaintOptions, Palette};
use bmux_tui_components::world::{Camera, Vec3};

use super::Handled;
use super::camera::{CameraMode, Cameras, FAR, NEAR, Pose};
use super::hud::{self, HudInfo, HudLayout, RaceHud, Tone};
use super::keymap::{Action, Keymap};
use super::minimap::{MapFrame, Minimap};
use super::scene3d::{CarDraw, Extras, Scene3d};
use crate::game::car::{CarId, Controls, Role};
use crate::game::city::CityConfig;
use crate::game::collision::ImpactTarget;
use crate::game::input::{Control, InputState, KeyPhase, LegacyHold};
use crate::game::race::{Phase, RaceConfig, RaceEvent};
use crate::game::{DT, GameEvent, ModeConfig, PLAYER, World, WorldConfig};

/// A second, in the accumulator's units (sixtieths of a nanosecond).
const STEP: u128 = 1_000_000_000;
/// The most time one frame catches up (a stall longer than this is skipped, not replayed).
const MAX_CATCH_UP: Duration = Duration::from_millis(250);
/// Steps after the player finishes before the results show.
const RESULTS_DELAY: u64 = 150;
/// How little (m) the camera may move between frames for the view to count as still.
const STILL: f64 = 0.005;
/// How many frames in a row the view must be still before it is dithered, so a camera that
/// settles near [`STILL`] does not switch dithering (a repaint of the whole view) on and off.
pub const STILL_FRAMES: u32 = 4;
/// A speed change (m/s) in one impact that counts as a crash.
const CRASH: f64 = 3.0;

/// How a game is set up (the start screen changes these).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Frames drawn per second.
    pub fps: u32,
    /// The city's, the traffic's and the race's seed.
    pub seed: u64,
    /// A race (or free roam).
    pub race: bool,
    /// Rivals in a race.
    pub rivals: u32,
    /// Laps of a race.
    pub laps: u32,
    /// The cells' colours.
    pub palette: Palette,
    /// Round the cells' colour channels to multiples of this (`0`: exact).
    pub quantize: u8,
    /// Keep a cell's colours while its pixels move less than this per channel (`0`: off).
    pub hold: u8,
    /// Dither the 256-colour palette while the view moves too (by default only a still view
    /// is dithered: a moving one changes every cell anyway, and dithering makes neighbouring
    /// cells differ, which costs three to four times the output).
    pub dither_in_motion: bool,
    /// Pixels per cell (columns, rows) of the full-resolution view a pixel presenter shows
    /// over the cells, when the frame's presenter draws pictures; `None` always paints cells
    /// only.
    pub pixel_density: Option<[u16; 2]>,
    /// Show frame timings.
    pub stats: bool,
}

/// The default pixels per cell of the full-resolution view (a cell of a typical monospace
/// font at scale 1).
pub const PIXEL_DENSITY: [u16; 2] = [8, 16];

/// The default quantization step of the cells' colour channels: at most two levels from the
/// scene, hard to see, and about 5% less output while driving (R5 measurements).
pub const QUANTIZE: u8 = 4;

/// The image key of the full-resolution view.
pub const VIEW_IMAGE: &str = "city_racer.view";

impl Default for Options {
    fn default() -> Self {
        Self {
            fps: 30,
            seed: 42,
            race: true,
            rivals: 5,
            laps: 2,
            palette: Palette::TrueColor,
            quantize: QUANTIZE,
            hold: 0,
            dither_in_motion: false,
            pixel_density: Some(PIXEL_DENSITY),
            stats: false,
        }
    }
}

impl Options {
    /// The world these options start.
    #[must_use]
    pub fn world_config(&self) -> WorldConfig {
        WorldConfig {
            seed: self.seed,
            city: CityConfig {
                seed: self.seed,
                ..CityConfig::default()
            },
            mode: if self.race {
                ModeConfig::Race(RaceConfig {
                    laps: self.laps,
                    rivals: self.rivals,
                    route_seed: self.seed ^ 0x5EED,
                    ..RaceConfig::default()
                })
            } else {
                ModeConfig::FreeRoam
            },
            ..WorldConfig::default()
        }
    }
}

/// Which screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// Choose a mode, rivals and a seed.
    Start,
    /// Driving.
    Driving,
    /// The pause menu.
    Paused,
    /// The race is over.
    Results,
}

/// A transient message.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Note {
    text: String,
    tone: Tone,
    until: u64,
}

/// The start menu's entries.
const START_ENTRIES: usize = 6;
/// The pause menu's entries.
const PAUSE_ENTRIES: usize = 5;

/// How long the last frame took.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameTiming {
    /// Drawing the 3D scene.
    pub render: Duration,
    /// Painting its cells.
    pub paint: Duration,
    /// Painting the HUD and the minimap.
    pub hud: Duration,
}

/// The game.
pub struct Racer {
    options: Options,
    keymap: Keymap,
    screen: Screen,
    world: World,
    scene: Scene3d,
    map: Minimap,
    input: InputState,
    cameras: Cameras,
    prev: Vec<(CarId, Pose)>,
    clock: Option<Instant>,
    accumulator: u128,
    alpha: f64,
    note: Option<Note>,
    start_choice: usize,
    pause_choice: usize,
    results_choice: usize,
    big_map: bool,
    backdrop_time: f64,
    finished: Option<u64>,
    driven: u64,
    cars: Vec<CarDraw>,
    help: Vec<(String, &'static str)>,
    timing: FrameTiming,
    /// Where the last frame's camera stood and looked, to dither only a still view.
    last_view: Option<(Vec3, Vec3)>,
    /// Frames in a row the camera has stood still.
    still_frames: u32,
}

impl Racer {
    /// The start screen over the city of `options`.
    #[must_use]
    pub fn new(options: Options) -> Self {
        let world = World::new(options.world_config());
        let scene = Scene3d::new(world.city(), world.race().map(|race| &race.route));
        let map = Minimap::new(world.city(), world.race().map(|race| &race.route));
        let cameras = Cameras::new(world.player());
        let keymap = Keymap::default();
        let help = keymap.menu_help();
        Self {
            options,
            keymap,
            screen: Screen::Start,
            world,
            scene,
            map,
            input: InputState::new(LegacyHold::default()),
            cameras,
            prev: Vec::new(),
            clock: None,
            accumulator: 0,
            alpha: 0.0,
            note: None,
            start_choice: 0,
            pause_choice: 0,
            results_choice: 0,
            big_map: false,
            backdrop_time: 0.0,
            finished: None,
            driven: 0,
            cars: Vec::new(),
            help,
            timing: FrameTiming::default(),
            last_view: None,
            still_frames: 0,
        }
    }

    /// A game already driving (no start screen).
    #[must_use]
    pub fn driving(options: Options) -> Self {
        let mut racer = Self::new(options);
        racer.begin();
        racer
    }

    /// The options.
    #[must_use]
    pub const fn options(&self) -> Options {
        self.options
    }

    /// Draw the view at `density` pixels per cell for presenters that draw pictures (`None`:
    /// cells only); see [`Options::pixel_density`].
    pub const fn set_pixel_density(&mut self, density: Option<[u16; 2]>) {
        self.options.pixel_density = density;
    }

    /// The screen showing.
    #[must_use]
    pub const fn screen(&self) -> Screen {
        self.screen
    }

    /// The simulation.
    #[must_use]
    pub const fn world(&self) -> &World {
        &self.world
    }

    /// The simulation, for scripted scenes.
    pub const fn world_mut(&mut self) -> &mut World {
        &mut self.world
    }

    /// The held keys and smoothed controls.
    #[must_use]
    pub const fn input(&self) -> &InputState {
        &self.input
    }

    /// The 3D scene (its last frame and counts).
    #[must_use]
    pub const fn scene(&self) -> &Scene3d {
        &self.scene
    }

    /// The camera drawing.
    #[must_use]
    pub const fn camera_mode(&self) -> CameraMode {
        self.cameras.mode
    }

    /// The transient message showing, if any.
    #[must_use]
    pub fn note(&self) -> Option<&str> {
        self.note
            .as_ref()
            .filter(|note| self.world.tick() < note.until)
            .map(|note| note.text.as_str())
    }

    /// The cars the last `render` drew, at their poses between the last two steps.
    #[must_use]
    pub fn drawn_cars(&self) -> &[CarDraw] {
        &self.cars
    }

    /// The last frame's timing (measured only with `stats`).
    #[must_use]
    pub const fn timing(&self) -> FrameTiming {
        self.timing
    }

    /// Put the chase camera back behind the player (after a scripted move).
    pub fn snap_camera(&mut self) {
        self.cameras.snap(self.world.player());
        self.prev.clear();
    }

    /// Start a fresh game with the current options.
    fn begin(&mut self) {
        self.world = World::new(self.options.world_config());
        let route = self.world.race().map(|race| &race.route);
        self.scene = Scene3d::new(self.world.city(), route);
        self.map = Minimap::new(self.world.city(), route);
        let mode = self.cameras.mode;
        self.cameras = Cameras::new(self.world.player());
        self.cameras.mode = mode;
        let exact = self.input.held.tracks_releases();
        self.input = InputState::new(LegacyHold::default());
        if exact {
            self.input.expect_releases();
        }
        self.prev.clear();
        self.accumulator = 0;
        self.alpha = 0.0;
        self.note = None;
        self.finished = None;
        self.driven = 0;
        self.big_map = false;
        self.screen = Screen::Driving;
        self.help = self.keymap.driving_help();
    }

    /// Back to the start screen (a fresh city of the current options behind it).
    fn back_to_start(&mut self) {
        self.begin();
        self.screen = Screen::Start;
        self.help = self.keymap.menu_help();
    }

    /// Start the clock at `now`; returns when the first animation frame is due (now).
    pub const fn start(&mut self, now: Instant) -> Instant {
        self.clock = Some(now);
        now
    }

    /// An animation frame at `now`: advance the simulation (or the start screen's camera);
    /// returns when the next frame is due (`None` while paused: nothing moves).
    pub fn frame(&mut self, now: Instant) -> Option<Instant> {
        let elapsed = self
            .clock
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last))
            .min(MAX_CATCH_UP);
        match self.screen {
            Screen::Paused => {
                self.clock = None;
                return None;
            }
            Screen::Start => self.backdrop_time += elapsed.as_secs_f64(),
            Screen::Driving | Screen::Results => self.advance(elapsed),
        }
        self.clock = Some(now);
        Some(now + Duration::from_secs(1) / self.options.fps.max(1))
    }

    /// Run the steps `elapsed` makes due.
    fn advance(&mut self, elapsed: Duration) {
        self.accumulator += elapsed.as_nanos() * 60;
        while self.accumulator >= STEP {
            self.accumulator -= STEP;
            self.step();
        }
        // Below one step: exact in a double.
        #[allow(clippy::cast_precision_loss)]
        let alpha = self.accumulator as f64 / STEP as f64;
        self.alpha = alpha;
    }

    /// One fixed step of the simulation.
    fn step(&mut self) {
        let tick = self.world.tick();
        let controls = if self.screen == Screen::Driving {
            self.input
                .controls(tick, DT, self.world.player().forward_speed())
        } else {
            Controls::BRAKE
        };
        self.prev.clear();
        self.prev
            .extend(self.world.cars().iter().map(|car| (car.id, Pose::of(car))));
        self.world.step(controls);
        self.cameras.chase.step(self.world.player(), DT);
        if self.screen == Screen::Driving {
            self.driven += 1;
        }
        self.read_events();
        if let Some(finished) = self.finished
            && self.screen == Screen::Driving
            && self.world.tick() >= finished + RESULTS_DELAY
        {
            self.input.release_all();
            self.results_choice = 0;
            self.screen = Screen::Results;
            self.help = self.keymap.menu_help();
        }
    }

    fn say(&mut self, text: String, tone: Tone, ticks: u64) {
        self.note = Some(Note {
            text,
            tone,
            until: self.world.tick() + ticks,
        });
    }

    fn read_events(&mut self) {
        let gates = self
            .world
            .race()
            .map_or(0, |race| race.route.checkpoints.len());
        let mass = self.world.player().spec.mass;
        let events: Vec<GameEvent> = self.world.events().to_vec();
        for event in events {
            match event {
                GameEvent::Impact(impact)
                    if (impact.car == PLAYER || impact.target == ImpactTarget::Car(PLAYER))
                        && impact.strength / mass > CRASH =>
                {
                    self.say("CRASH!".to_owned(), Tone::Bad, 50);
                }
                GameEvent::Race(RaceEvent::Started) => self.say("GO!".to_owned(), Tone::Good, 60),
                GameEvent::Race(RaceEvent::Checkpoint { car, index })
                    if car == PLAYER && index != 0 =>
                {
                    self.say(format!("Gate {index}/{gates}"), Tone::Good, 45);
                }
                GameEvent::Race(RaceEvent::WrongCheckpoint { car, expected, .. })
                    if car == PLAYER =>
                {
                    self.say(format!("Wrong gate: find gate {expected}"), Tone::Bad, 90);
                }
                GameEvent::Race(RaceEvent::Lap {
                    car,
                    lap,
                    ticks,
                    best,
                }) if car == PLAYER => {
                    let best = if best { "  best!" } else { "" };
                    self.say(
                        format!("Lap {lap}  {}{best}", hud::lap_time(ticks)),
                        Tone::Good,
                        120,
                    );
                }
                GameEvent::Race(RaceEvent::Finished { car, position, .. }) if car == PLAYER => {
                    self.say(format!("Finished P{position}!"), Tone::Good, RESULTS_DELAY);
                    self.finished = Some(self.world.tick());
                }
                _ => {}
            }
        }
    }

    /// A terminal event (a key press, the mouse, focus) at `now`.
    pub fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        match event {
            Event::Key(stroke) => self.key(*stroke, KeyEventKind::Press, now),
            Event::Mouse(mouse) => {
                if self.screen == Screen::Driving && self.cameras.mouse(*mouse) {
                    Handled::REDRAW
                } else {
                    Handled::NONE
                }
            }
            Event::Focus(FocusEvent::Lost) => {
                // Releases sent while unfocused never arrive.
                self.input.release_all();
                Handled::NONE
            }
            Event::Resize(_) => Handled::REDRAW,
            _ => Handled::NONE,
        }
    }

    /// A key press, auto-repeat or release (`kind`) at `now`.
    pub fn key(&mut self, stroke: KeyStroke, kind: KeyEventKind, now: Instant) -> Handled {
        if kind == KeyEventKind::Release {
            // Any release shows the terminal reports them: hold keys exactly from now on.
            self.input.expect_releases();
        }
        let action = if kind == KeyEventKind::Release {
            self.keymap.released(stroke)
        } else {
            self.keymap.action(stroke)
        };
        let Some(action) = action else {
            return Handled::NONE;
        };
        let phase = match kind {
            KeyEventKind::Press => KeyPhase::Press,
            KeyEventKind::Repeat => KeyPhase::Repeat,
            KeyEventKind::Release => KeyPhase::Release,
        };
        if self.screen == Screen::Driving {
            return self.drive_key(action, phase);
        }
        if phase == KeyPhase::Release {
            return Handled::NONE;
        }
        let pressed = phase == KeyPhase::Press;
        match self.screen {
            Screen::Start => self.start_key(action, pressed, now),
            Screen::Paused => self.pause_key(action, pressed, now),
            Screen::Results => self.results_key(action, pressed, now),
            Screen::Driving => Handled::NONE,
        }
    }

    fn drive_key(&mut self, action: Action, phase: KeyPhase) -> Handled {
        if let Action::Drive(control) = action {
            self.input.key(control, phase, self.world.tick());
            return Handled::NONE;
        }
        if phase != KeyPhase::Press {
            return Handled::NONE;
        }
        match action {
            Action::Reset => {
                self.world.reset_player();
                self.snap_camera();
                self.say("Back on the road".to_owned(), Tone::Info, 60);
                Handled::REDRAW
            }
            Action::Camera => {
                self.cameras.mode = self.cameras.mode.next();
                self.say(
                    format!("{} camera", self.cameras.mode.label()),
                    Tone::Info,
                    45,
                );
                Handled::REDRAW
            }
            Action::Map => {
                self.big_map = !self.big_map;
                Handled::REDRAW
            }
            Action::Pause => {
                self.input.release_all();
                self.pause_choice = 0;
                self.screen = Screen::Paused;
                self.help = self.keymap.menu_help();
                Handled::REDRAW
            }
            Action::Quit => Handled::QUIT,
            Action::Select | Action::Drive(_) => Handled::NONE,
        }
    }

    /// Back to driving from a menu: the animation restarts now.
    fn resume(&mut self, now: Instant) -> Handled {
        self.screen = Screen::Driving;
        self.help = self.keymap.driving_help();
        self.clock = Some(now);
        Handled::animate(Some(now))
    }

    fn start_key(&mut self, action: Action, pressed: bool, now: Instant) -> Handled {
        let choice = self.start_choice;
        let step = match action {
            Action::Drive(Control::Left) => -1,
            Action::Drive(Control::Right) => 1,
            _ => 0,
        };
        match action {
            Action::Drive(Control::Throttle) => {
                self.start_choice = (choice + START_ENTRIES - 1) % START_ENTRIES;
            }
            Action::Drive(Control::Brake) => self.start_choice = (choice + 1) % START_ENTRIES,
            Action::Drive(Control::Left | Control::Right) => {
                let options = &mut self.options;
                let before = *options;
                match choice {
                    1 => options.race = !options.race,
                    2 => options.rivals = options.rivals.saturating_add_signed(step).min(7),
                    3 => options.laps = options.laps.saturating_add_signed(step).clamp(1, 9),
                    4 => options.seed = options.seed.saturating_add_signed(i64::from(step)),
                    _ => {}
                }
                if *options != before {
                    self.back_to_start();
                }
            }
            Action::Select if pressed => match choice {
                0 => {
                    self.begin();
                    return self.resume(now);
                }
                1 => {
                    self.options.race = !self.options.race;
                    self.back_to_start();
                }
                5 => return Handled::QUIT,
                _ => {}
            },
            Action::Quit if pressed => return Handled::QUIT,
            _ => return Handled::NONE,
        }
        Handled::REDRAW
    }

    fn pause_key(&mut self, action: Action, pressed: bool, now: Instant) -> Handled {
        let choice = self.pause_choice;
        match action {
            Action::Drive(Control::Throttle) => {
                self.pause_choice = (choice + PAUSE_ENTRIES - 1) % PAUSE_ENTRIES;
            }
            Action::Drive(Control::Brake) => self.pause_choice = (choice + 1) % PAUSE_ENTRIES,
            Action::Pause if pressed => return self.resume(now),
            Action::Select if pressed => match choice {
                0 => return self.resume(now),
                1 => {
                    self.begin();
                    return self.resume(now);
                }
                2 => self.cameras.mode = self.cameras.mode.next(),
                3 => {
                    self.back_to_start();
                    self.clock = Some(now);
                    return Handled::animate(Some(now));
                }
                _ => return Handled::QUIT,
            },
            Action::Quit if pressed => return Handled::QUIT,
            _ => return Handled::NONE,
        }
        Handled::REDRAW
    }

    fn results_key(&mut self, action: Action, pressed: bool, now: Instant) -> Handled {
        match action {
            Action::Drive(Control::Left | Control::Right | Control::Throttle | Control::Brake) => {
                self.results_choice = 1 - self.results_choice.min(1);
            }
            Action::Select if pressed => {
                if self.results_choice == 0 {
                    self.begin();
                    return self.resume(now);
                }
                self.back_to_start();
            }
            Action::Pause if pressed => self.back_to_start(),
            Action::Quit if pressed => return Handled::QUIT,
            _ => return Handled::NONE,
        }
        Handled::REDRAW
    }

    /// Every car's drawn pose, between the last two steps.
    fn collect_cars(&mut self) {
        self.cars.clear();
        for car in self.world.cars() {
            let now = Pose::of(car);
            let pose = self
                .prev
                .binary_search_by(|(id, _)| id.cmp(&car.id))
                .ok()
                .map_or(now, |found| self.prev[found].1.lerp(now, self.alpha));
            let transform = car.transform();
            self.cars.push(CarDraw {
                id: car.id,
                role: car.role,
                paint: car.paint,
                pose,
                size: [transform.length, transform.width, transform.height],
                wheel_angle: transform.wheel_angle,
                braking: transform.braking,
                damage: transform.damage,
            });
        }
    }

    /// The start screen's camera: circling the city's centre.
    fn backdrop_camera(&self) -> Camera {
        let center = self.world.city().bounds.center();
        let angle = self.backdrop_time.mul_add(0.06, 0.7);
        let eye = Vec3::new(
            110.0f64.mul_add(libm::sin(angle), center.x),
            48.0,
            110.0f64.mul_add(libm::cos(angle), center.z),
        );
        Camera::new(eye, Vec3::new(center.x, 6.0, center.z))
            .fov(60.0_f64.to_radians())
            .clip(NEAR, FAR)
    }

    /// Paint the whole screen, `area`.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        self.collect_cars();
        let player = self
            .cars
            .first()
            .map_or_else(|| Pose::of(self.world.player()), |car| car.pose);
        let camera = if self.screen == Screen::Start {
            self.backdrop_camera()
        } else {
            self.cameras.camera(self.alpha, player)
        };
        let tick = self.world.tick();
        let race = self.world.race();
        let extras = Extras {
            next_gate: race
                .filter(|race| race.phase != Phase::Finished)
                .and_then(|race| race.racers.first())
                .filter(|progress| progress.finish_tick.is_none())
                .and_then(|progress| usize::try_from(progress.next).ok()),
            ghost: race
                .and_then(|race| race.ghost_at(tick))
                .map(|(pos, heading)| Pose {
                    pos,
                    heading,
                    speed: 0.0,
                }),
        };
        let timed = self.options.stats;
        let started = timed.then(Instant::now);
        self.scene.render(
            self.world.city(),
            tick,
            area.size(),
            &camera,
            &self.cars,
            extras,
        );
        // A presenter that draws pictures shows pixels: the view drawn again at its density,
        // as an image over the cells (which stay what a cell presenter shows, and what the
        // pointer hits).
        let density = self
            .options
            .pixel_density
            .filter(|_| cx.picture_capabilities().draws_pictures());
        if let Some(density) = density {
            self.scene.render_pixels(
                self.world.city(),
                tick,
                area.size(),
                density,
                &camera,
                &self.cars,
                extras,
            );
        }
        let rendered = timed.then(Instant::now);
        let options = self.paint_options(&camera);
        self.scene.paint(
            cx,
            i32::from(area.x),
            i64::from(area.y),
            options,
            self.options.hold,
        );
        if density.is_some() {
            cx.push_image(FrameBuffer::image(
                ImageKey::new(VIEW_IMAGE),
                self.scene.image(),
                area,
            ));
        }
        let painted = timed.then(Instant::now);
        let mut over = Vec::new();
        match self.screen {
            Screen::Start => self.paint_start(cx, area, &mut over),
            Screen::Driving => self.paint_driving(cx, area, &mut over),
            Screen::Paused => {
                self.paint_driving(cx, area, &mut over);
                self.paint_pause(cx, area, &mut over);
            }
            Screen::Results => self.paint_results(cx, area, &mut over),
        }
        if density.is_some() {
            // The image is shown above the cells: what the HUD painted over the view hides it.
            for rect in over {
                cx.occlude_images(LocalRect::terminal(rect));
            }
        }
        if let (Some(started), Some(rendered), Some(painted)) = (started, rendered, painted) {
            self.timing = FrameTiming {
                render: rendered - started,
                paint: painted - rendered,
                hud: painted.elapsed(),
            };
        }
    }

    /// How this frame's cells are painted: the options' palette, dithered only once the
    /// camera has stood still for [`STILL_FRAMES`] frames (unless dithering in motion was asked
    /// for).
    fn paint_options(&mut self, camera: &Camera) -> PaintOptions {
        let unmoved = self.last_view.is_some_and(|(eye, target)| {
            (eye - camera.eye).length() < STILL && (target - camera.target).length() < STILL
        });
        self.last_view = Some((camera.eye, camera.target));
        self.still_frames = if unmoved {
            self.still_frames.saturating_add(1)
        } else {
            0
        };
        let still = self.still_frames >= STILL_FRAMES;
        let palette = match self.options.palette {
            Palette::Xterm256 { dither: true } if !still && !self.options.dither_in_motion => {
                Palette::Xterm256 { dither: false }
            }
            palette => palette,
        };
        PaintOptions {
            palette,
            quantize: self.options.quantize,
        }
    }

    /// What the race panel of the HUD shows (`None` in free roam).
    #[must_use]
    pub fn race_hud(&self) -> Option<RaceHud> {
        let race = self.world.race()?;
        let progress = race.racers.first()?;
        let tick = self.world.tick();
        let laps = race.config.laps;
        let gates = u32::try_from(race.route.checkpoints.len()).unwrap_or(0);
        let position = race
            .standings(self.world.cars())
            .iter()
            .find(|standing| standing.car == PLAYER)
            .map_or(0, |standing| standing.position);
        Some(RaceHud {
            lap: (progress.laps + 1).min(laps),
            laps,
            lap_ticks: if progress.finish_tick.is_some() {
                progress.lap_times.last().copied().unwrap_or(0)
            } else {
                tick.saturating_sub(progress.lap_start)
            },
            best: progress.best_lap,
            last: progress.lap_times.last().copied(),
            position,
            racers: u32::try_from(race.racers.len()).unwrap_or(0),
            // Before the start line: no gate yet; after the last gate (`next` wraps to the
            // line): all of them.
            gate: match (progress.started, progress.next) {
                (false, _) => 0,
                (true, 0) => gates,
                (true, next) => next,
            },
            gates,
        })
    }

    /// Paint the HUD and the minimap over the view, adding the rectangles they cover to
    /// `over`.
    fn paint_driving(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect, over: &mut Vec<Rect>) {
        let tick = self.world.tick();
        let countdown = self
            .world
            .race()
            .filter(|race| race.phase == Phase::Countdown)
            .map(|race| race.countdown_left(tick).div_ceil(60))
            .filter(|seconds| *seconds > 0)
            .map(|seconds| seconds.to_string());
        let note = self
            .note
            .as_ref()
            .filter(|note| tick < note.until)
            .map(|note| (note.text.as_str(), note.tone));
        let message = note.or_else(|| countdown.as_deref().map(|text| (text, Tone::Info)));
        let player = self.world.player();
        let stats = self.options.stats.then(|| {
            let counts = self.scene.counts();
            format!(
                "render {:.2} ms  paint {:.2} ms  hud {:.2} ms  {} statics  {} tris",
                self.timing.render.as_secs_f64() * 1000.0,
                self.timing.paint.as_secs_f64() * 1000.0,
                self.timing.hud.as_secs_f64() * 1000.0,
                counts.statics,
                counts.raster.triangles_rasterized,
            )
        });
        let info = HudInfo {
            speed: player.forward_speed().abs() * 3.6,
            top_speed: 180.0,
            damage: player.damage,
            camera: self.cameras.mode.label(),
            race: self.race_hud(),
            driven: self.driven,
            traffic: self.world.traffic().agents.len(),
            message,
            help: &self.help,
            stats: stats.as_deref(),
        };
        hud::paint(cx, area, &info, over);
        let layout = HudLayout::of(area);
        let next_gate = self.world.race().and_then(|race| {
            let progress = race.racers.first()?;
            race.route
                .checkpoints
                .get(usize::try_from(progress.next).ok()?)
                .map(|gate| gate.pos)
        });
        let center = self.cars.first().map_or(player.pos, |car| car.pose.pos);
        if self.big_map {
            let rect = Rect::new(
                area.x + area.width / 8,
                area.y + area.height / 8,
                area.width - area.width / 4,
                area.height - area.height / 4,
            );
            over.push(rect);
            self.map.paint(
                cx,
                &MapFrame {
                    rect,
                    center,
                    across: 520.0,
                    cars: &self.cars,
                    next_gate,
                    overview: true,
                },
            );
        } else {
            over.push(layout.map);
            self.map.paint(
                cx,
                &MapFrame {
                    rect: layout.map,
                    center,
                    across: 240.0,
                    cars: &self.cars,
                    next_gate,
                    overview: false,
                },
            );
        }
    }

    fn paint_pause(&self, cx: &mut PaintCx<'_, '_>, area: Rect, over: &mut Vec<Rect>) {
        let items = [
            MenuItem::new("resume", "Resume"),
            MenuItem::new("restart", "Restart"),
            MenuItem::new("camera", format!("Camera: {}", self.cameras.mode.label())),
            MenuItem::new("start", "Start screen"),
            MenuItem::new("quit", "Quit"),
        ];
        over.push(hud::paint_menu(
            cx,
            area,
            "pause",
            "Paused",
            &items,
            self.pause_choice,
        ));
    }

    fn paint_start(&self, cx: &mut PaintCx<'_, '_>, area: Rect, over: &mut Vec<Rect>) {
        let options = self.options;
        let mode = if options.race { "race" } else { "free roam" };
        let items = [
            MenuItem::new("start", "Start"),
            MenuItem::new("mode", format!("Mode     ‹ {mode} ›")),
            MenuItem::new("rivals", format!("Rivals   ‹ {} ›", options.rivals)),
            MenuItem::new("laps", format!("Laps     ‹ {} ›", options.laps)),
            MenuItem::new("seed", format!("Seed     ‹ {} ›", options.seed)),
            MenuItem::new("quit", "Quit"),
        ];
        let title = Rect::new(area.x, area.y + 1, area.width, 1);
        let text = "CITY RACER";
        let style = Style::new()
            .fg(hud::ACCENT)
            .bg(hud::PANEL)
            .add_modifier(Modifier::BOLD);
        let width = u16::try_from(text.len() + 4).unwrap_or(0).min(area.width);
        let title =
            Rect::new(title.x + (title.width - width) / 2, title.y, width, 1).intersection(area);
        cx.fill(LocalRect::terminal(title), " ", style);
        over.push(title);
        cx.write_line(
            LocalRect::terminal(title),
            &Line::from_spans([Span::styled(format!("  {text}"), style)]),
        );
        over.push(hud::paint_menu(
            cx,
            area,
            "start",
            "New game",
            &items,
            self.start_choice,
        ));
        self.paint_help(cx, area, over);
    }

    fn paint_help(&self, cx: &mut PaintCx<'_, '_>, area: Rect, over: &mut Vec<Rect>) {
        let layout = HudLayout::of(area);
        if layout.help.is_empty() {
            return;
        }
        let entries: Vec<(&str, &str)> = self
            .help
            .iter()
            .map(|(keys, action)| (keys.as_str(), *action))
            .collect();
        hud::keys(cx, layout.help, &entries);
        over.push(layout.help);
    }

    fn paint_results(&self, cx: &mut PaintCx<'_, '_>, area: Rect, over: &mut Vec<Rect>) {
        let Some(race) = self.world.race() else {
            return;
        };
        let header = Style::new().add_modifier(Modifier::BOLD);
        let mut body = vec![Line::from_spans([Span::styled(
            format!(
                "{:<4}{:<10}{:>10}{:>10}",
                "Pos", "Driver", "Best lap", "Time"
            ),
            header,
        )])];
        for standing in race.standings(self.world.cars()) {
            let progress = race
                .racers
                .iter()
                .find(|progress| progress.car == standing.car);
            let name = match self.world.car(standing.car).map(|car| car.role) {
                Some(Role::Player) => "You".to_owned(),
                Some(Role::Rival(n)) => format!("Rival {}", n + 1),
                _ => "?".to_owned(),
            };
            let best = progress
                .and_then(|progress| progress.best_lap)
                .map_or_else(|| "-".to_owned(), hud::lap_time);
            let time = progress
                .and_then(|progress| progress.finish_tick)
                .map_or_else(
                    || "racing".to_owned(),
                    |finish| hud::lap_time(finish.saturating_sub(race.start_tick)),
                );
            let line = format!(
                "{:<4}{name:<10}{best:>10}{time:>10}",
                format!("P{}", standing.position)
            );
            body.push(if standing.car == PLAYER {
                Line::from_spans([Span::styled(
                    line,
                    Style::new().fg(hud::ACCENT).add_modifier(Modifier::BOLD),
                )])
            } else {
                Line::from(line)
            });
        }
        let actions = [
            ActionButton::new("again", "Race again"),
            ActionButton::new("start", "Start screen"),
        ];
        over.push(hud::paint_results(
            cx,
            area,
            &body,
            &actions,
            self.results_choice,
        ));
        self.paint_help(cx, area, over);
    }
}
