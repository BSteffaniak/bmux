//! The `city_racer` example driven through its real front end (`examples/city_racer/racer/`)
//! with scripted keys and a fixed clock: frame snapshots of its key states (the start screen,
//! driving behind the chase camera, the moment of a crash, the pause menu, the race results,
//! an 80 x 24 terminal), a scripted driver finishing a race through the same code, and how key
//! presses, repeats and releases become held controls.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod frame_snapshot_support;

// The tests use part of the core's and the front end's API.
#[allow(dead_code)]
#[path = "../examples/city_racer/game/mod.rs"]
mod game;
#[allow(dead_code)]
#[path = "../examples/city_racer/racer/mod.rs"]
mod racer;

use std::time::{Duration, Instant};

use bmux_keyboard::csi_u::KeyEventKind;
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, FocusEvent};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::terminal::Terminal;
use bmux_tui_components::raster3d::Palette;

use game::PLAYER;
use game::input::Control;
use game::math::Vec2;
use racer::app::Screen;
use racer::camera::CameraMode;
use racer::keymap::{Action, Keymap};
use racer::{Options, Racer};

/// One frame of the fixed clock: three 60 Hz steps.
const FRAME: Duration = Duration::from_millis(50);
const AREA: Rect = Rect::new(0, 0, 100, 30);
const SMALL: Rect = Rect::new(0, 0, 80, 24);

/// A racer and its fixed clock.
struct Game {
    racer: Racer,
    now: Instant,
}

impl Game {
    fn new(racer: Racer) -> Self {
        let mut game = Self {
            racer,
            now: Instant::now(),
        };
        let _ = game.racer.start(game.now);
        game
    }

    fn driving(options: Options) -> Self {
        Self::new(Racer::driving(options))
    }

    /// A game in a terminal that reports releases (kitty's keyboard protocol): the release of
    /// the Enter that started it arrives first.
    fn kitty(options: Options) -> Self {
        let mut game = Self::driving(options);
        game.release(KeyCode::Enter);
        game
    }

    /// Advance `frames` frames.
    fn run(&mut self, frames: u32) {
        for _ in 0..frames {
            self.now += FRAME;
            let _ = self.racer.frame(self.now);
        }
    }

    fn key(&mut self, code: KeyCode, kind: KeyEventKind) {
        let _ = self.racer.key(KeyStroke::simple(code), kind, self.now);
    }

    fn press(&mut self, code: KeyCode) {
        self.key(code, KeyEventKind::Press);
    }

    fn release(&mut self, code: KeyCode) {
        self.key(code, KeyEventKind::Release);
    }

    /// Paint and check against `tests/frame_snapshots/{name}.snap`.
    fn check(&mut self, name: &str, area: Rect) {
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        self.racer.render(&mut PaintCx::new(&mut frame), area);
        frame_snapshot_support::check(name, &frame);
    }

    fn throttle(&self) -> f64 {
        self.racer.world().player().controls.throttle
    }
}

fn free_roam() -> Options {
    Options {
        race: false,
        ..Options::default()
    }
}

/// A presenter that draws pictures (a GPU window, a browser) gets the view drawn again at the
/// options' pixel density as an image over the cells, hidden wherever the HUD covers it; the
/// cells are exactly what a cell presenter gets, and `--cells` (no density) stages nothing.
#[test]
fn pixel_presenters_get_the_view_at_full_resolution() {
    use bmux_tui::damage::Damage;
    use bmux_tui::image::{ImagePayload, ImagePixelFormat};
    use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
    use bmux_tui::presentation::{PreparedPresentation, PresentationState};

    fn prepare(racer: &mut Racer, capabilities: PictureCapabilities) -> PreparedPresentation {
        let mut state = PresentationState::new(AREA);
        state.set_picture_capabilities(capabilities);
        state
            .prepare(Damage::Full, |cx| racer.render(cx, AREA))
            .expect("a frame")
    }

    let pixels = PictureCapabilities::native(NativeProjections::Projective);
    let mut game = Game::kitty(Options::default());
    game.run(60);
    game.press(KeyCode::Up);
    game.run(30);
    let cells = prepare(&mut game.racer, PictureCapabilities::CELLS_ONLY);
    assert_eq!(cells.image_scene().placements().len(), 0);
    let drawn = prepare(&mut game.racer, pixels);
    assert_eq!(drawn.buffer(), cells.buffer(), "the cells do not change");
    let [dx, dy] = racer::app::PIXEL_DENSITY;
    let expected = game.racer.scene().image();
    assert_eq!(
        game.racer.scene().pixel_frame().pixels(),
        bmux_tui::geometry::Size::new(AREA.width * dx, AREA.height * dy)
    );
    // The image shows the scene the cells show: each half-block pixel matches the pixels of
    // the dense frame around the same point, in what was drawn there (its depth) and its colour.
    let (depth, colour) = mismatches(
        game.racer.scene().frame(),
        game.racer.scene().pixel_frame(),
        [dx, dy],
    );
    // About 0.1% differ (edges a pixel apart); without the cars in the dense view, 9%.
    assert!(
        depth < 0.01,
        "{depth} of the half-block pixels differ in depth"
    );
    assert!(
        colour < 0.01,
        "{colour} of the half-block pixels differ in colour"
    );
    let placements: Vec<_> = drawn.image_scene().placements().collect();
    assert_ne!(placements.len(), 0);
    for placement in &placements {
        assert_eq!(placement.payload, expected);
        assert!(matches!(
            placement.payload,
            ImagePayload::Pixels {
                width: 800,
                height: 480,
                format: ImagePixelFormat::Rgb8,
                ..
            }
        ));
        assert_eq!(placement.destination, AREA);
    }
    // Where the image shows: the middle of the view, not the HUD's panels.
    let shows = |x: u16, y: u16| {
        placements.iter().any(|placement| {
            let visible = placement.clip.intersection(placement.destination);
            x >= visible.x && x < visible.right() && y >= visible.y && y < visible.bottom()
        })
    };
    assert!(shows(AREA.width / 2, AREA.height / 2));
    let layout = racer::hud::HudLayout::of(AREA);
    for rect in [layout.status, layout.gauges, layout.map, layout.help] {
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                assert!(!shows(x, y), "({x}, {y}) under the HUD");
            }
        }
    }
    // The pause menu hides it too.
    game.press(KeyCode::Escape);
    let paused = prepare(&mut game.racer, pixels);
    assert!(!paused.image_scene().placements().any(|placement| {
        placement
            .clip
            .intersection(placement.destination)
            .contains(bmux_tui::geometry::Point::new(
                AREA.width / 2,
                AREA.height / 2,
            ))
    }));
    // Forced cells: nothing staged, the same cells.
    let mut cells_only = Game::kitty(Options {
        pixel_density: None,
        ..Options::default()
    });
    cells_only.run(60);
    let frame = prepare(&mut cells_only.racer, pixels);
    assert_eq!(frame.image_scene().placements().len(), 0);
}

/// The shares of `half`'s pixels (two per cell) whose depth, and whose colour, no pixel of
/// `dense` (drawn at `density` per cell) next to the same point of the view has: depths within
/// 4% of each other (or both nothing drawn), colours within 24 in every channel. A pixel of the
/// half-block view samples the middle of its half cell, which in the dense view lies between
/// four pixels.
fn mismatches(
    half: &bmux_tui_components::raster3d::FrameBuffer,
    dense: &bmux_tui_components::raster3d::FrameBuffer,
    [dx, dy]: [u16; 2],
) -> (f64, f64) {
    let size = half.pixels();
    let (hx, hy) = (dx / 2, dy / 4);
    let mut depth = 0_u32;
    let mut colour = 0_u32;
    for y in 0..size.height {
        for x in 0..size.width {
            let near = [(hx - 1, hy - 1), (hx, hy - 1), (hx - 1, hy), (hx, hy)]
                .map(|(ox, oy)| (x * dx + ox, y * (dy / 2) + oy));
            let (want_depth, want) = (half.depth(x, y), half.pixel(x, y).expect("a pixel"));
            if !near
                .iter()
                .any(|&(px, py)| match (want_depth, dense.depth(px, py)) {
                    (None, None) => true,
                    (Some(a), Some(b)) => (a - b).abs() <= a.max(b) * 0.04,
                    _ => false,
                })
            {
                depth += 1;
            }
            if !near.iter().any(|&(px, py)| {
                let got = dense.pixel(px, py).expect("a pixel");
                want.r.abs_diff(got.r) <= 24
                    && want.g.abs_diff(got.g) <= 24
                    && want.b.abs_diff(got.b) <= 24
            }) {
                colour += 1;
            }
        }
    }
    let total = f64::from(size.width) * f64::from(size.height);
    (f64::from(depth) / total, f64::from(colour) / total)
}

/// Dithering is anchored to the screen and decided by the pixels alone, so a view that does not
/// change repaints nothing, dithered or not; a moving view is painted without dithering unless
/// asked (it would change every cell anyway, and dithered cells cost three to four times the
/// output), and dithered again once it has stood still for a few frames.
#[test]
fn a_still_view_repaints_nothing() {
    for options in [
        Options::default(),
        Options {
            palette: Palette::Xterm256 { dither: true },
            ..Options::default()
        },
    ] {
        let mut game = Game::kitty(options);
        game.run(60);
        game.press(KeyCode::Up);
        game.run(20);
        game.press(KeyCode::Escape);
        let mut terminal = Terminal::new(Vec::new(), AREA);
        // Cells the terminal rewrote.
        let mut draw = |game: &mut Game| {
            let racer = &mut game.racer;
            terminal
                .draw(|cx| racer.render(cx, AREA))
                .expect("draw")
                .changed_cells
        };
        // The first frame paints everything; the camera has stopped, so once it has stood
        // still for `STILL_FRAMES` frames the view is dithered.
        assert!(draw(&mut game) > 0);
        for _ in 1..racer::app::STILL_FRAMES {
            assert_eq!(draw(&mut game), 0, "{:?}", options.palette);
        }
        let dithered = draw(&mut game);
        assert_eq!(
            dithered > 0,
            options.palette == Palette::Xterm256 { dither: true },
            "{dithered}"
        );
        assert_eq!(draw(&mut game), 0, "{:?}", options.palette);
        assert_eq!(draw(&mut game), 0, "{:?}", options.palette);
    }
}

#[test]
fn start_screen() {
    let mut game = Game::new(Racer::new(Options::default()));
    game.run(10);
    assert_eq!(game.racer.screen(), Screen::Start);
    game.check("city_racer_start", AREA);
    // Changing the seed builds another city behind the menu; Enter on Start drives.
    for code in [KeyCode::Down, KeyCode::Down, KeyCode::Down, KeyCode::Down] {
        game.press(code);
    }
    game.press(KeyCode::Right);
    assert_eq!(game.racer.options().seed, 43);
    assert_eq!(game.racer.world().config().city.seed, 43);
    for code in [KeyCode::Up, KeyCode::Up, KeyCode::Up, KeyCode::Up] {
        game.press(code);
    }
    game.press(KeyCode::Enter);
    assert_eq!(game.racer.screen(), Screen::Driving);
}

#[test]
fn driving_behind_the_chase_camera() {
    let mut game = Game::kitty(Options::default());
    // The countdown (three seconds), then three seconds at full throttle.
    game.run(60);
    game.press(KeyCode::Up);
    game.run(60);
    let speed = game.racer.world().player().forward_speed();
    assert!(speed > 8.0, "speed {speed}");
    assert_eq!(game.racer.camera_mode(), CameraMode::Chase);
    game.check("city_racer_driving", AREA);
    let counts = game.racer.scene().counts();
    assert!(counts.statics > 50 && counts.statics < game.racer.scene().static_count());
    assert!(counts.raster.pixels_written > 0);
}

#[test]
fn a_crash_darkens_the_car_and_says_so() {
    let mut game = Game::kitty(free_roam());
    // Put the car 14 m in front of a building's west wall, heading east at 20 m/s.
    let building = game.racer.world().city().buildings[0].clone();
    let center = building.footprint.center();
    let start = Vec2::new(building.footprint.min.x - 14.0, center.z);
    game.racer.world_mut().place_car(PLAYER, start, 0.0, 20.0);
    game.racer.snap_camera();
    game.press(KeyCode::Char('w'));
    let mut frames = 0;
    while game.racer.note() != Some("CRASH!") {
        game.run(1);
        frames += 1;
        assert!(frames < 40, "no crash");
    }
    game.run(1);
    let damage = game.racer.world().player().damage;
    assert!(damage > 0.05, "damage {damage}");
    game.check("city_racer_crash", AREA);
}

#[test]
fn pause_menu_freezes_the_game() {
    let mut game = Game::driving(Options::default());
    game.run(70);
    game.press(KeyCode::Char('p'));
    assert_eq!(game.racer.screen(), Screen::Paused);
    let tick = game.racer.world().tick();
    game.now += FRAME * 20;
    assert_eq!(
        game.racer.frame(game.now),
        None,
        "nothing animates while paused"
    );
    assert_eq!(game.racer.world().tick(), tick);
    game.check("city_racer_paused", AREA);
    // Down to "Camera" and choose it, then resume with Esc.
    game.press(KeyCode::Down);
    game.press(KeyCode::Down);
    game.press(KeyCode::Enter);
    assert_eq!(game.racer.camera_mode(), CameraMode::Hood);
    game.press(KeyCode::Escape);
    assert_eq!(game.racer.screen(), Screen::Driving);
    game.run(1);
    assert_eq!(
        game.racer.world().tick(),
        tick + 3,
        "a stall while paused is not replayed"
    );
}

#[test]
fn pause_releases_held_keys() {
    let mut game = Game::kitty(free_roam());
    game.press(KeyCode::Char('w'));
    game.run(30);
    assert!(game.throttle() > 0.99, "throttle {}", game.throttle());
    // W's release arrives while the pause menu shows, where it means nothing.
    game.press(KeyCode::Char('p'));
    game.press(KeyCode::Escape);
    assert_eq!(game.racer.screen(), Screen::Driving);
    game.run(3);
    assert!(game.throttle() < 1e-9, "throttle {}", game.throttle());
}

#[test]
fn a_long_stall_is_capped() {
    let mut game = Game::driving(free_roam());
    game.run(2);
    let tick = game.racer.world().tick();
    // Ten seconds without a frame catch up a quarter of a second (15 steps), no more.
    game.now += Duration::from_secs(10);
    let _ = game.racer.frame(game.now);
    assert_eq!(game.racer.world().tick(), tick + 15);
}

#[test]
fn frames_between_steps_interpolate() {
    let mut game = Game::kitty(free_roam());
    game.press(KeyCode::Char('w'));
    game.run(40);
    let before = game.racer.world().player().pos;
    // Half a frame is 1.5 steps: one step runs and half a step is left over, so the car is
    // drawn halfway between its poses before and after that step.
    game.now += FRAME / 2;
    let _ = game.racer.frame(game.now);
    let after = game.racer.world().player().pos;
    assert!((after - before).length() > 0.1, "the car moves");
    let mut buffer = Buffer::empty(SMALL);
    let mut frame = Frame::new(&mut buffer);
    game.racer.render(&mut PaintCx::new(&mut frame), SMALL);
    let drawn = game
        .racer
        .drawn_cars()
        .iter()
        .find(|car| car.id == PLAYER)
        .expect("the player is drawn")
        .pose
        .pos;
    let halfway = before.lerp(after, 0.5);
    assert!(
        (drawn - halfway).length() < 1e-9,
        "drawn {drawn:?}, halfway {halfway:?}"
    );
}

#[test]
fn the_gate_count_starts_at_zero() {
    let mut game = Game::kitty(Options::default());
    game.run(1);
    let race = game.racer.world().race().expect("a race");
    assert!(!race.racers[0].started);
    let hud = game.racer.race_hud().expect("a race panel");
    assert_eq!(hud.gate, 0);
    assert!(hud.gates > 0);
}

#[test]
fn a_small_terminal_keeps_the_hud() {
    let mut game = Game::driving(Options::default());
    game.run(40);
    game.check("city_racer_small", SMALL);
    // The frame (cells and every metadata channel) replays from its picture and through the
    // picture cache exactly as it paints.
    frame_snapshot_support::check_replay("city_racer_small", SMALL.width, SMALL.height, |cx| {
        game.racer.render(cx, SMALL);
    });
}

#[test]
fn cameras_cycle() {
    let mut game = Game::driving(free_roam());
    for mode in [CameraMode::Hood, CameraMode::Orbit, CameraMode::Chase] {
        game.press(KeyCode::Char('c'));
        assert_eq!(game.racer.camera_mode(), mode);
        // Every camera draws the city.
        let mut buffer = Buffer::empty(SMALL);
        let mut frame = Frame::new(&mut buffer);
        game.racer.render(&mut PaintCx::new(&mut frame), SMALL);
        assert!(game.racer.scene().counts().raster.pixels_written > 1000);
    }
}

/// The controls a scripted driver wants: which of throttle, brake, left and right to hold.
fn wanted_keys(racer: &Racer) -> [bool; 4] {
    let world = racer.world();
    let player = world.player();
    let Some(race) = world.race() else {
        return [false; 4];
    };
    let index = race.line.nearest(player.pos, 0, race.line.points.len());
    let target = race.line.point(index + 7);
    let steer = game::traffic::pursue(player, target);
    let wanted = race.line.speed(index + 3) * 0.8;
    let speed = player.forward_speed();
    [
        speed < wanted,
        speed > wanted + 3.0,
        steer > 0.08,
        steer < -0.08,
    ]
}

/// Race one lap with a scripted driver pressing and releasing keys; returns the game when the
/// results show (or after four simulated minutes).
fn scripted_race() -> Game {
    let mut game = Game::kitty(Options {
        rivals: 2,
        laps: 1,
        ..Options::default()
    });
    let codes = [KeyCode::Up, KeyCode::Down, KeyCode::Left, KeyCode::Right];
    let mut held = [false; 4];
    let mut stuck = 0;
    for _ in 0..(4 * 60 * 20) {
        // Stuck against something for two seconds: put the car back on the road (`r`).
        let race_started = game
            .racer
            .world()
            .race()
            .is_some_and(game::race::Race::is_live);
        stuck = if race_started && game.racer.world().player().speed() < 0.5 {
            stuck + 1
        } else {
            0
        };
        if stuck > 40 {
            game.press(KeyCode::Char('r'));
            game.release(KeyCode::Char('r'));
            stuck = 0;
        }
        let wanted = wanted_keys(&game.racer);
        for k in 0..4 {
            if wanted[k] != held[k] {
                let kind = if wanted[k] {
                    KeyEventKind::Press
                } else {
                    KeyEventKind::Release
                };
                game.key(codes[k], kind);
                held[k] = wanted[k];
            }
        }
        game.run(1);
        if game.racer.screen() == Screen::Results {
            break;
        }
    }
    game
}

#[test]
fn a_scripted_driver_finishes_a_race() {
    let mut game = scripted_race();
    assert_eq!(
        game.racer.screen(),
        Screen::Results,
        "the race did not finish"
    );
    let race = game.racer.world().race().expect("a race");
    let player = &race.racers[0];
    assert_eq!(player.lap_times.len(), 1);
    assert!(player.finish_tick.is_some());
    assert!(game.racer.input().held.tracks_releases());
    game.check("city_racer_results", AREA);
    // The same script reaches the same state.
    let again = scripted_race();
    assert_eq!(again.racer.world().digest(), game.racer.world().digest());
    // Race again.
    game.press(KeyCode::Enter);
    assert_eq!(game.racer.screen(), Screen::Driving);
    assert_eq!(game.racer.world().tick(), 0);
}

#[test]
fn keys_map_to_controls() {
    let keymap = Keymap::default();
    let action = |code, modifiers| {
        keymap.action(KeyStroke {
            key: code,
            modifiers,
        })
    };
    let none = Modifiers::NONE;
    let shift = Modifiers {
        shift: true,
        ..Modifiers::NONE
    };
    for (codes, control) in [
        ([KeyCode::Up, KeyCode::Char('w')], Control::Throttle),
        ([KeyCode::Down, KeyCode::Char('s')], Control::Brake),
        ([KeyCode::Left, KeyCode::Char('a')], Control::Left),
        ([KeyCode::Right, KeyCode::Char('d')], Control::Right),
        ([KeyCode::Space, KeyCode::Char(' ')], Control::Handbrake),
    ] {
        for code in codes {
            assert_eq!(action(code, none), Some(Action::Drive(control)));
        }
    }
    // Shifted letters (as typed or as bound) still drive.
    assert_eq!(
        action(KeyCode::Char('W'), shift),
        Some(Action::Drive(Control::Throttle))
    );
    assert_eq!(action(KeyCode::Char('r'), none), Some(Action::Reset));
    assert_eq!(action(KeyCode::Char('c'), none), Some(Action::Camera));
    assert_eq!(action(KeyCode::Char('p'), none), Some(Action::Pause));
    assert_eq!(action(KeyCode::Escape, none), Some(Action::Pause));
    assert_eq!(action(KeyCode::Char('q'), none), Some(Action::Quit));
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };
    assert_eq!(action(KeyCode::Char('c'), ctrl), Some(Action::Quit));
    assert_eq!(action(KeyCode::Char('w'), ctrl), None);
    // A release ends its key's hold whatever modifiers come with it.
    assert_eq!(
        keymap.released(KeyStroke {
            key: KeyCode::Char('w'),
            modifiers: ctrl,
        }),
        Some(Action::Drive(Control::Throttle))
    );
    assert_eq!(keymap.keys(Action::Drive(Control::Throttle)), "↑/W");
}

#[test]
fn a_release_ends_a_hold_exactly() {
    let mut game = Game::driving(free_roam());
    assert!(!game.racer.input().held.tracks_releases());
    // The first release (of any key) switches to exact holds.
    game.release(KeyCode::Enter);
    assert!(game.racer.input().held.tracks_releases());
    game.press(KeyCode::Char('w'));
    game.run(30);
    assert!(game.throttle() > 0.99, "throttle {}", game.throttle());
    // Repeats while held change nothing.
    game.key(KeyCode::Char('w'), KeyEventKind::Repeat);
    game.run(30);
    assert!(game.throttle() > 0.99);
    game.release(KeyCode::Char('w'));
    game.run(3);
    assert!(game.throttle() < 1e-9, "throttle {}", game.throttle());
    // A tap shorter than a frame still lets go.
    game.press(KeyCode::Up);
    game.release(KeyCode::Up);
    game.run(3);
    assert!(game.throttle() < 1e-9);
    game.press(KeyCode::Up);
    game.run(60);
    assert!(game.throttle() > 0.99);
    // A release with ctrl held (pressed while W was down) still lets go.
    let _ = game.racer.key(
        KeyStroke {
            key: KeyCode::Up,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        },
        KeyEventKind::Release,
        game.now,
    );
    game.run(3);
    assert!(game.throttle() < 1e-9, "throttle {}", game.throttle());
    game.press(KeyCode::Up);
    game.run(60);
    assert!(game.throttle() > 0.99);
    // Focus moving away releases everything (its release would never arrive).
    let _ = game.racer.handle(&Event::Focus(FocusEvent::Lost), game.now);
    game.run(3);
    assert!(game.throttle() < 1e-9);
}

#[test]
fn a_legacy_press_holds_for_a_while() {
    let mut game = Game::driving(free_roam());
    // One press without a release holds for the first window (33 ticks), then lets go.
    game.press(KeyCode::Char('w'));
    game.run(8);
    assert!(game.throttle() > 0.99);
    game.run(8);
    assert!(game.throttle() < 1e-9, "throttle {}", game.throttle());
    // Presses arriving as auto-repeat does (every 50 ms here) keep it held.
    for frame in 0..30 {
        game.press(KeyCode::Char('w'));
        game.run(1);
        if frame >= 4 {
            assert!(game.throttle() > 0.99, "throttle {}", game.throttle());
        }
    }
    assert!(!game.racer.input().held.tracks_releases());
}

#[test]
fn reset_puts_the_car_back_on_the_road() {
    let mut game = Game::driving(free_roam());
    let building = game.racer.world().city().buildings[0].clone();
    let lot = building.footprint.center();
    game.racer
        .world_mut()
        .place_car(PLAYER, lot + Vec2::new(0.0, 0.0), 1.0, 0.0);
    game.press(KeyCode::Char('r'));
    let city = game.racer.world().city();
    let pos = game.racer.world().player().pos;
    assert_eq!(city.surface_at(pos), game::city::Surface::Road);
    assert_eq!(game.racer.note(), Some("Back on the road"));
}

/// Frame time at 200 x 60 (rendering, painting the cells, the HUD and minimap) and the bytes a
/// terminal writes per frame, driving down the city at speed. Run in release:
/// `cargo test --release -p bmux_tui_components --features raster3d,plane,progress-bar,dialog,menu --test city_racer_frames -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, run in release"]
#[allow(clippy::too_many_lines)] // The table of measured variants.
fn racer_frame_metrics() {
    let only = std::env::var("RACER_METRICS").unwrap_or_default();
    let true_colour = Options {
        quantize: 0,
        hold: 0,
        ..Options::default()
    };
    let dithered = Palette::Xterm256 { dither: true };
    let variants: [(&str, Options); 11] = [
        ("true colour", true_colour),
        ("true colour, quantize 4 (the default)", Options::default()),
        (
            "true colour, quantize 8",
            Options {
                quantize: 8,
                ..true_colour
            },
        ),
        (
            "true colour, hold 4",
            Options {
                hold: 4,
                ..true_colour
            },
        ),
        (
            "true colour, hold 8",
            Options {
                hold: 8,
                ..true_colour
            },
        ),
        (
            "true colour, quantize 4, hold 6",
            Options {
                quantize: 4,
                hold: 6,
                ..true_colour
            },
        ),
        (
            "xterm 256",
            Options {
                palette: Palette::Xterm256 { dither: false },
                ..true_colour
            },
        ),
        (
            "xterm 256, dithered",
            Options {
                palette: dithered,
                dither_in_motion: true,
                ..true_colour
            },
        ),
        (
            "xterm 256, dithered, hold 8",
            Options {
                palette: dithered,
                dither_in_motion: true,
                hold: 8,
                ..true_colour
            },
        ),
        (
            "xterm 256, dithered, quantize 8",
            Options {
                palette: dithered,
                dither_in_motion: true,
                quantize: 8,
                ..true_colour
            },
        ),
        (
            "xterm 256, dithered while still",
            Options {
                palette: dithered,
                ..true_colour
            },
        ),
    ];
    for area in [Rect::new(0, 0, 200, 60), Rect::new(0, 0, 120, 40)] {
        for (name, options) in variants {
            if only.is_empty() || name.contains(only.as_str()) {
                measure(name, options, area, None);
            }
        }
    }
    if only.is_empty() || only.contains("size") {
        for area in [Rect::new(0, 0, 200, 60), Rect::new(0, 0, 300, 90)] {
            measure(
                "true colour, quantize 4 (the default)",
                Options::default(),
                area,
                None,
            );
        }
        // The full-resolution view a pixel presenter shows: the view drawn again at 8 x 16 and
        // its image, over the same cells.
        measure(
            "pixels 8x16",
            Options::default(),
            Rect::new(0, 0, 200, 60),
            Some([8, 16]),
        );
        measure(
            "pixels 4x8",
            Options::default(),
            Rect::new(0, 0, 200, 60),
            Some([4, 8]),
        );
    }
}

/// Drive down the city at speed (steering with the scripted driver) and time 144 frames at
/// `area` after 16 warm-up frames; with `pixels`, prepare frames for a pixel presenter drawn
/// at that density instead of drawing them through a terminal.
fn measure(name: &str, options: Options, area: Rect, pixels: Option<[u16; 2]>) {
    use bmux_tui::damage::Damage;
    use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
    use bmux_tui::presentation::PresentationState;

    let mut game = Game::kitty(Options {
        stats: true,
        pixel_density: pixels.or(options.pixel_density),
        ..options
    });
    // Through the countdown and up to speed.
    game.run(60);
    game.press(KeyCode::Up);
    game.run(40);
    let mut terminal = Terminal::new(Vec::new(), area);
    let mut presentation = PresentationState::new(area);
    if pixels.is_some() {
        presentation
            .set_picture_capabilities(PictureCapabilities::native(NativeProjections::Projective));
    }
    let mut render = Vec::new();
    let mut paint = Vec::new();
    let mut hud = Vec::new();
    let mut draw = Vec::new();
    let mut bytes = Vec::new();
    let mut steering = [false; 2];
    for frame in 0..160 {
        let wanted = wanted_keys(&game.racer);
        for (k, code) in [(0, KeyCode::Left), (1, KeyCode::Right)] {
            if wanted[k + 2] != steering[k] {
                steering[k] = wanted[k + 2];
                game.key(
                    code,
                    if steering[k] {
                        KeyEventKind::Press
                    } else {
                        KeyEventKind::Release
                    },
                );
            }
        }
        game.now += Duration::from_millis(33);
        let _ = game.racer.frame(game.now);
        let before = terminal.writer().len();
        let started = Instant::now();
        let racer = &mut game.racer;
        if pixels.is_some() {
            let prepared = presentation
                .prepare(Damage::Full, |cx| racer.render(cx, area))
                .expect("a frame");
            assert_ne!(prepared.image_scene().placements().len(), 0);
        } else {
            terminal.draw(|cx| racer.render(cx, area)).expect("draw");
        }
        let took = started.elapsed();
        if frame >= 16 {
            let timing = game.racer.timing();
            render.push(timing.render);
            paint.push(timing.paint);
            hud.push(timing.hud);
            draw.push(took);
            bytes.push(terminal.writer().len() - before);
        }
    }
    let median = |values: &mut Vec<Duration>| {
        values.sort_unstable();
        values[values.len() / 2].as_secs_f64() * 1000.0
    };
    bytes.sort_unstable();
    let counts = game.racer.scene().counts();
    println!(
        "racer {}x{}, {name}: render {:.2} ms, paint {:.2} ms, hud {:.2} ms, whole draw {:.2} ms; bytes per frame median {} (p90 {}, max {}); statics {} of {} ({} far), cars {}, triangles {} rasterized of {} submitted, pixels {}; static triangles {}",
        area.width,
        area.height,
        median(&mut render),
        median(&mut paint),
        median(&mut hud),
        median(&mut draw),
        bytes[bytes.len() / 2],
        bytes[bytes.len() * 9 / 10],
        bytes[bytes.len() - 1],
        counts.statics,
        game.racer.scene().static_count(),
        counts.far,
        counts.cars,
        counts.raster.triangles_rasterized,
        counts.raster.triangles_submitted,
        counts.raster.pixels_written,
        game.racer.scene().static_triangles(),
    );
    if let Some([dx, dy]) = pixels {
        let dense = game.racer.scene().pixel_counts();
        println!(
            "racer {}x{} at {dx}x{dy}, {name}: {} far, triangles {} rasterized of {} submitted, pixels {}",
            area.width,
            area.height,
            dense.far,
            dense.raster.triangles_rasterized,
            dense.raster.triangles_submitted,
            dense.raster.pixels_written,
        );
    }
}
