//! The `city_racer` example driven through its real front end (`examples/city_racer/racer/`)
//! with scripted keys and a fixed clock: frame snapshots of its key states (the start screen,
//! driving behind the chase camera, the moment of a crash, the pause menu, the race results,
//! an 80 x 24 terminal), a scripted driver finishing a race through the same code, and how key
//! presses, repeats and releases become held controls.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod frame_snapshot_support;
#[path = "city_racer_support/images.rs"]
mod images;

// The tests use part of the core's and the front end's API.
#[allow(dead_code)]
#[path = "../examples/city_racer/game/mod.rs"]
mod game;
#[allow(dead_code)]
#[path = "../examples/city_racer/racer/mod.rs"]
mod racer;

use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use bmux_color::Rgb;
use bmux_keyboard::csi_u::KeyEventKind;
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, FocusEvent};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::terminal::Terminal;
use bmux_tui_components::raster3d::{CpuBackend, Palette, Transform, View};
use bmux_tui_components::world::{Camera, Vec3};

use game::PLAYER;
use game::car::Role;
use game::city::{City, Lane, LaneKind, Road};
use game::input::Control;
use game::math::Vec2;
use racer::app::Screen;
use racer::camera::{CHASE_FOV, CameraMode, Pose, flat, ground, heading_yaw};
use racer::keymap::{Action, Keymap};
use racer::look::{Access, TimeOfDay};
use racer::minimap;
use racer::scene3d::{Extras, FrameInput, Scene3d, Showing};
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
    fn new(mut racer: Racer) -> Self {
        racer.keep_frames();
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
    let expected = game.racer.scene().image().expect("an image").clone();
    assert_eq!(
        game.racer
            .scene()
            .pixel_frame()
            .expect("a kept frame")
            .pixels(),
        bmux_tui::geometry::Size::new(AREA.width * dx, AREA.height * dy)
    );
    // The image shows the scene the cells show: each half-block pixel matches the pixels of
    // the dense frame around the same point, in what was drawn there (its depth) and its colour.
    let (depth, colour, _) = mismatches(
        game.racer.scene().frame().expect("a kept frame"),
        game.racer.scene().pixel_frame().expect("a kept frame"),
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
                format: ImagePixelFormat::Rgba8Opaque,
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

/// The racer's frames, pinned by digests recorded before the renderer was accelerated: the
/// half-block view's pixels, the dense view's, and what its image shows (its red, green and
/// blue bytes, after the sky, the speed lines and the palette's contrast).
#[test]
fn drawn_frames_keep_the_digests_of_the_reference() {
    bmux_cpu_dispatch::testing::for_each_tier(|tier| {
        let digests = drawn_frames(CpuBackend::new);
        assert_eq!(digests, REFERENCE_FRAMES, "{tier:?}: {digests:#018x?}");
    });
    let machine = std::thread::available_parallelism().map_or(4, NonZeroUsize::get);
    for threads in [1, 2, 7, machine] {
        let threads = NonZeroUsize::new(threads).expect("some");
        let digests = drawn_frames(|| CpuBackend::new().threads(threads));
        assert_eq!(
            digests, REFERENCE_FRAMES,
            "{threads} threads: {digests:#018x?}"
        );
    }
}

/// Each game's name and the digests of its frame, its dense frame and the image shown, drawn
/// by a `backend` each.
fn drawn_frames(backend: impl Fn() -> CpuBackend) -> Vec<(&'static str, u64, u64, u64)> {
    use bmux_tui::damage::Damage;
    use bmux_tui::image::{ImagePayload, ImagePixelFormat};
    use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
    use bmux_tui::presentation::PresentationState;

    // Down the middle of the longest road, fast enough for the speed lines.
    let fast = |access: Access| {
        let mut game = Game::kitty(Options {
            access,
            ..free_roam()
        });
        let city = game.racer.world().city();
        let road = city
            .roads
            .iter()
            .max_by(|a, b| a.start.distance(a.end).total_cmp(&b.start.distance(b.end)))
            .expect("a road")
            .clone();
        let along = (road.end - road.start).normalized();
        let start = road.start + along * 12.0;
        game.racer
            .world_mut()
            .place_car(PLAYER, start, along.angle(), 48.0);
        game.racer.snap_camera();
        game.press(KeyCode::Char('w'));
        game.run(4);
        let speed = game.racer.world().player().forward_speed();
        assert!(game.racer.speed_lines(speed) > 0.5, "{speed}");
        game
    };
    let contrast = Access {
        high_contrast: true,
        ..Access::default()
    };
    let games = vec![
        ("day", racing(TimeOfDay::Day, Access::default())),
        ("night", racing(TimeOfDay::Night, Access::default())),
        ("rain", racing(TimeOfDay::Rain, Access::default())),
        ("crash at night", crash(TimeOfDay::Night)),
        ("fast", fast(Access::default())),
        ("fast, high contrast", fast(contrast)),
    ];
    games
        .into_iter()
        .map(|(name, mut game)| {
            let mut state = PresentationState::new(AREA);
            state.set_picture_capabilities(PictureCapabilities::native(
                NativeProjections::Projective,
            ));
            let racer = &mut game.racer;
            racer.draw_with(Box::new(backend()));
            let prepared = state
                .prepare(Damage::Full, |cx| racer.render(cx, AREA))
                .expect("a frame");
            let payload = prepared
                .image_scene()
                .placements()
                .next()
                .map(|placement| placement.payload.clone());
            let Some(ImagePayload::Pixels { bytes, format, .. }) = payload else {
                panic!("{name}: no image");
            };
            let channels = if format == ImagePixelFormat::Rgb8 {
                3
            } else {
                4
            };
            let shown = bytes
                .chunks_exact(channels)
                .flat_map(|pixel| &pixel[..3])
                .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                    (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
                });
            let scene = game.racer.scene();
            (
                name,
                scene.frame().expect("a kept frame").digest(),
                scene.pixel_frame().expect("a kept frame").digest(),
                shown,
            )
        })
        .collect()
}

/// What [`drawn_frames_keep_the_digests_of_the_reference`] pins.
const REFERENCE_FRAMES: [(&str, u64, u64, u64); 6] = [
    (
        "day",
        0xc164_dbcd_3e6e_a111,
        0x6be3_45f7_d87f_02e3,
        0xa6aa_22bc_b935_cde7,
    ),
    (
        "night",
        0xaaad_2858_bf58_5434,
        0xccdb_4820_cb6e_73b2,
        0x9fba_6b3f_6bbd_528d,
    ),
    (
        "rain",
        0x9a0c_c999_ce29_0f07,
        0xf96d_b5f9_dc93_dadd,
        0x379d_7bea_8e50_0b1c,
    ),
    (
        "crash at night",
        0xbbd3_73de_cc8d_b1e9,
        0x5750_a0dc_cc98_972b,
        0xb34b_7db0_5c02_81a1,
    ),
    (
        "fast",
        0xa837_12cd_9ee3_b74a,
        0x2ffd_d9a4_c581_9094,
        0x2444_78a0_1760_f3b8,
    ),
    (
        "fast, high contrast",
        0xe83c_d17f_8d1e_4e80,
        0xea68_57c2_c321_6fef,
        0x11b3_fed3_d8f4_5f29,
    ),
];

/// The view a pixel presenter gets is the same scene as the cells in every time of day: at
/// night, in the rain and in a crash it has the same point lights, sprites (sparks, rain, and
/// tail lights as far as its detail reaches), skid marks and billboards, and its pixels match
/// the half-block view's.
#[test]
fn pixel_presenters_get_the_lights_particles_and_boards() {
    use bmux_tui::damage::Damage;
    use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
    use bmux_tui::presentation::PresentationState;

    let pixels = PictureCapabilities::native(NativeProjections::Projective);
    // Where the half-block view draws far buildings as boxes (their lit windows one glow per
    // band, at night), the dense view keeps every window: about 3% of the pixels differ in
    // colour at night and 8% in the rain's nearer threshold, under 1% without far meshes;
    // against the average of each half-block pixel's footprint in the dense view (what a far
    // glow stands for), 2% and 7%. Facing a wall in a crash, nothing is far. Rain streaks
    // are a half-block pixel wide in the cells and two pixels wide in the dense view, so
    // about 1% of the rain's half-block pixels show a streak the dense view draws finer.
    let cases = vec![
        (
            "night",
            racing(TimeOfDay::Night, Access::default()),
            (0.01, 0.05),
        ),
        ("crash at night", crash(TimeOfDay::Night), (0.01, 0.01)),
        (
            "rain",
            racing(TimeOfDay::Rain, Access::default()),
            (0.015, 0.1),
        ),
    ];
    for (name, mut game, (most_depth, most_colour)) in cases {
        let mut state = PresentationState::new(AREA);
        state.set_picture_capabilities(pixels);
        let racer = &mut game.racer;
        let prepared = state
            .prepare(Damage::Full, |cx| racer.render(cx, AREA))
            .expect("a frame");
        assert_ne!(prepared.image_scene().placements().len(), 0, "{name}");
        let scene = game.racer.scene();
        let (half, dense) = (scene.counts(), scene.pixel_counts());
        assert!(half.lights > 0 && half.sprites > 0, "{name}: {half:?}");
        // Lamps are gathered from what the view's frustum finds, whose guard band is a few
        // pixels: wider in cells at two pixels per cell, so a lamp at the edge may light one.
        assert!(
            dense.lights.abs_diff(half.lights) <= 2,
            "{name}: {} and {} lights",
            dense.lights,
            half.lights
        );
        // The denser view keeps cars' detail farther out, tail lights among it.
        assert!(dense.sprites >= half.sprites, "{name}: sprites");
        assert_eq!(dense.streaks, half.streaks, "{name}: streaks");
        assert_eq!(dense.skids, half.skids, "{name}: skid marks");
        assert_eq!(dense.boards, half.boards, "{name}: billboards");
        let (depth, colour, averaged) = mismatches(
            scene.frame().expect("a kept frame"),
            scene.pixel_frame().expect("a kept frame"),
            racer::app::PIXEL_DENSITY,
        );
        eprintln!("{name}: depth {depth:.4} colour {colour:.4} averaged {averaged:.4}");
        assert!(depth < most_depth, "{name}: {depth} differ in depth");
        assert!(colour < most_colour, "{name}: {colour} differ in colour");
    }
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
) -> (f64, f64, f64) {
    let size = half.pixels();
    let (hx, hy) = (dx / 2, dy / 4);
    let mut depth = 0_u32;
    let mut colour = 0_u32;
    let mut averaged = 0_u32;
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
            let close = |got: Rgb| {
                want.r.abs_diff(got.r) <= 24
                    && want.g.abs_diff(got.g) <= 24
                    && want.b.abs_diff(got.b) <= 24
            };
            if !near
                .iter()
                .any(|&(px, py)| close(dense.pixel(px, py).expect("a pixel")))
            {
                colour += 1;
                // The half cell's whole footprint in the dense view, averaged: what a pixel
                // of the half-block view stands for, where a far mesh shows the blend of
                // what the dense view resolves.
                let mut sum = [0_u32; 3];
                for py in y * (dy / 2)..(y + 1) * (dy / 2) {
                    for px in x * dx..(x + 1) * dx {
                        let got = dense.pixel(px, py).expect("a pixel");
                        sum[0] += u32::from(got.r);
                        sum[1] += u32::from(got.g);
                        sum[2] += u32::from(got.b);
                    }
                }
                let count = u32::from(dx) * u32::from(dy / 2);
                let mean = sum.map(|value| u8::try_from(value / count).unwrap_or(u8::MAX));
                if !close(Rgb::new(mean[0], mean[1], mean[2])) {
                    averaged += 1;
                }
            }
        }
    }
    let total = f64::from(size.width) * f64::from(size.height);
    (
        f64::from(depth) / total,
        f64::from(colour) / total,
        f64::from(averaged) / total,
    )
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

/// A race at `time`, three seconds after the start at full throttle.
fn racing(time: TimeOfDay, access: Access) -> Game {
    let mut game = Game::kitty(Options {
        time,
        access,
        ..Options::default()
    });
    game.run(60);
    game.press(KeyCode::Up);
    game.run(40);
    game
}

/// Free roam with the car 14 m in front of a building's west wall at 20 m/s and the
/// throttle held, run to the first frame after the crash.
fn crash(time: TimeOfDay) -> Game {
    let mut game = Game::kitty(Options {
        time,
        ..free_roam()
    });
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
    game
}

/// Free roam with the car sliding: placed at speed in the middle of a long road, then the
/// handbrake and a hard left for half a second.
fn drift(time: TimeOfDay) -> Game {
    let mut game = Game::kitty(Options {
        time,
        ..free_roam()
    });
    let city = game.racer.world().city();
    let road = city
        .roads
        .iter()
        .max_by(|a, b| a.start.distance(a.end).total_cmp(&b.start.distance(b.end)))
        .expect("a road")
        .clone();
    let along = (road.end - road.start).normalized();
    let lane = city.config.lane_width;
    let start = road.start + along * 12.0 - along.perp() * (lane * 0.5);
    game.racer
        .world_mut()
        .place_car(PLAYER, start, along.angle(), 22.0);
    game.racer.snap_camera();
    game.press(KeyCode::Char('w'));
    game.run(4);
    game.press(KeyCode::Space);
    game.press(KeyCode::Left);
    game.run(10);
    game
}

/// A race with the camera straight in front of the first billboard, 12 m out, with the field
/// of view that makes one of its cells one cell of `area`, so it is drawn as text.
fn billboard(area: Rect) -> Game {
    let mut game = Game::kitty(Options::default());
    game.run(20);
    let placement = game.racer.sites()[0].placement;
    let normal = placement.right.cross(placement.up);
    let distance = 12.0;
    // A row is two columns tall: `rows` rows span `rows · 2 · column` metres at `distance`.
    let fov = 2.0 * libm::atan(f64::from(area.height) * placement.column / distance);
    let camera = bmux_tui_components::world::Camera::new(
        placement.center.add_scaled(normal, distance),
        placement.center,
    )
    .fov(fov)
    .clip(racer::camera::NEAR, racer::camera::FAR);
    game.racer.set_camera(Some(camera));
    game
}

/// A race with the player on the road toward the first billboard's corner, `distance`
/// metres before it, behind the chase camera.
fn approaching_board(distance: f64) -> Game {
    let mut game = Game::kitty(Options::default());
    game.run(20);
    let (point, travel) = game.racer.sites()[0].approach;
    let lane = game.racer.world().city().config.lane_width;
    let at = point - travel * distance - travel.perp() * (lane * 0.5);
    game.racer
        .world_mut()
        .place_car(PLAYER, at, travel.angle(), 0.0);
    game.racer.snap_camera();
    game.run(1);
    game
}

/// Render `game` into a buffer of `area`.
fn render(game: &mut Game, area: Rect) -> Buffer {
    let mut buffer = Buffer::empty(area);
    let mut frame = Frame::new(&mut buffer);
    game.racer.render(&mut PaintCx::new(&mut frame), area);
    drop(frame);
    buffer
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

/// The longest road of `game`'s city: its number, itself, its direction, and its kerbside
/// lane that runs along it.
fn long_road(game: &Game) -> (u32, Road, Vec2, Lane) {
    let city = game.racer.world().city();
    let (number, road) = city
        .roads
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.start.distance(a.end).total_cmp(&b.start.distance(b.end)))
        .expect("a road");
    let number = u32::try_from(number).expect("few roads");
    let along = (road.end - road.start).normalized();
    let lane = road_lanes(city, number)
        .find(|lane| {
            matches!(lane.kind, LaneKind::Road { index: 0, .. })
                && lane.tangent(0.0).dot(along) > 0.99
        })
        .expect("a kerbside lane along the road")
        .clone();
    (number, road.clone(), along, lane)
}

/// The lanes of road `number`, both ways.
fn road_lanes(city: &City, number: u32) -> impl Iterator<Item = &Lane> {
    city.lanes
        .iter()
        .filter(move |lane| matches!(lane.kind, LaneKind::Road { road, .. } if road == number))
}

/// The pixel `point` projects to through `camera` over [`AREA`] (half blocks), if in front.
fn on_screen(camera: &Camera, point: Vec3) -> Option<[f64; 2]> {
    View::new(camera, AREA.size(), 2.0).and_then(|view| view.project(point))
}

/// The game's left is the screen's left: holding Left turns the car's heading toward `+z` in
/// the game (the core's convention), and on screen the car's nose swings left of its tail
/// while the world ahead swings right; on the minimap the same point ends up to the right of
/// the car's heading too.
#[test]
fn left_turns_left_on_screen_and_on_the_map() {
    let mut game = Game::kitty(free_roam());
    let (_, _, along, lane) = long_road(&game);
    game.racer
        .world_mut()
        .place_car(PLAYER, lane.point(10.0), along.angle(), 14.0);
    game.racer.snap_camera();
    game.press(KeyCode::Char('w'));
    game.run(2);
    let _ = render(&mut game, AREA);
    let before = game.racer.drawn_camera().expect("a camera");
    let player = game.racer.world().player().clone();
    // A fixed point 40 m straight ahead, near the middle of the view.
    let landmark = player.pos + player.forward() * 40.0;
    let [start_x, _] = on_screen(&before, ground(landmark, 1.0)).expect("ahead");
    let middle = f64::from(AREA.width) / 2.0;
    assert!((start_x - middle).abs() < 8.0, "landmark at {start_x}");

    game.press(KeyCode::Left);
    game.run(12);
    let _ = render(&mut game, AREA);
    let turned = game.racer.world().player().heading - player.heading;
    assert!(turned > 0.15, "the core turns left, toward +z: {turned}");
    let after = game.racer.drawn_camera().expect("a camera");
    let [end_x, _] = on_screen(&after, ground(landmark, 1.0)).expect("still ahead");
    assert!(
        end_x > start_x + 4.0,
        "turning left swings the world right: {start_x} -> {end_x}"
    );
    // The car's body as the scene places it (its model's front is +z): nose left of tail.
    let pose = game.racer.drawn_cars()[0].pose;
    for heading in [0.0, 1.0, -2.5, pose.heading] {
        let front = Transform::IDENTITY
            .yawed(heading_yaw(heading))
            .affine()
            .apply_vector(Vec3::Z);
        assert!((front - flat(Vec2::from_angle(heading))).length() < 1e-12);
    }
    let body = Transform::at(ground(pose.pos, 0.6))
        .yawed(heading_yaw(pose.heading))
        .affine();
    let [nose, _] = on_screen(&after, body.apply(Vec3::Z.scale(2.0))).expect("in view");
    let [tail, _] = on_screen(&after, body.apply(Vec3::Z.scale(-2.0))).expect("in view");
    assert!(nose < tail - 1.0, "nose {nose}, tail {tail}");
    // On the map (its y down), the landmark is now to the right of the car's heading.
    let (cx, cy) = minimap::on_plane(pose.pos);
    let (hx, hy) = minimap::on_plane(pose.pos + Vec2::from_angle(pose.heading));
    let (lx, ly) = minimap::on_plane(landmark);
    let side = (hx - cx).mul_add(ly - cy, -((hy - cy) * (lx - cx)));
    assert!(
        side > 0.0,
        "the landmark is right of the heading on the map: {side}"
    );
}

/// Traffic keeps right, as the core lays its lanes out, and the driver sees it so: from the
/// kerbside lane of a road, every lane running the same way is drawn right of the centre line
/// and every lane running the other way left of it, and an oncoming car is drawn on the left.
#[test]
fn traffic_drives_on_the_right_of_the_drivers_view() {
    let mut game = Game::kitty(free_roam());
    let (number, road, along, lane) = long_road(&game);
    let city = game.racer.world().city().clone();
    let ahead = road.start + along * 40.0;
    // A traffic car in the kerbside lane the other way, coming at the player 40 m ahead.
    let other = road_lanes(&city, number)
        .find(|other| {
            matches!(other.kind, LaneKind::Road { index: 0, .. })
                && other.tangent(0.0).dot(along) < -0.99
        })
        .expect("a kerbside lane the other way");
    let towards = other.tangent(0.0);
    let oncoming_at = other.point((ahead - other.point(0.0)).dot(towards));
    let oncoming = game
        .racer
        .world()
        .cars()
        .iter()
        .find(|car| car.role == Role::Traffic)
        .expect("traffic")
        .id;
    let world = game.racer.world_mut();
    world.place_car(PLAYER, lane.point(8.0), along.angle(), 0.0);
    world.place_car(oncoming, oncoming_at, towards.angle(), 0.0);
    game.racer.snap_camera();
    game.run(1);
    let _ = render(&mut game, AREA);
    let camera = game.racer.drawn_camera().expect("a camera");
    let [centre, _] = on_screen(&camera, ground(ahead, 0.0)).expect("ahead");
    let (mut same, mut opposite) = (0, 0);
    for candidate in road_lanes(&city, number) {
        let start = candidate.point(0.0);
        let tangent = candidate.tangent(0.0);
        let point = start + tangent * (ahead - start).dot(tangent);
        let [x, _] = on_screen(&camera, ground(point, 0.0)).expect("ahead");
        if tangent.dot(along) > 0.0 {
            same += 1;
            assert!(
                x > centre + 1.0,
                "a lane our way at {x}, the centre line at {centre}"
            );
        } else {
            opposite += 1;
            assert!(
                x < centre - 1.0,
                "a lane the other way at {x}, the centre line at {centre}"
            );
        }
    }
    assert!(
        same > 0 && opposite > 0,
        "{same} lanes our way, {opposite} the other"
    );
    // The oncoming car is drawn left of the centre line: the nearest thing at its pixel is
    // its body, at its depth.
    let drawn = game
        .racer
        .drawn_cars()
        .iter()
        .find(|car| car.id == oncoming)
        .expect("the oncoming car is drawn")
        .pose;
    let middle = ground(drawn.pos, 0.8);
    let [x, y] = on_screen(&camera, middle).expect("ahead");
    assert!(
        x < centre - 1.0,
        "the oncoming car at {x}, the centre line at {centre}"
    );
    let basis = camera.basis().expect("a basis");
    let depth = (middle - camera.eye).dot(basis.forward);
    // Whole pixels: the projection is on screen, well inside the buffer.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let drawn_depth = game
        .racer
        .scene()
        .frame()
        .expect("a kept frame")
        .depth(x as u16, y as u16)
        .expect("something drawn there");
    assert!(
        (drawn_depth - depth).abs() < 1.5,
        "the car's body ({depth} m) is what is drawn there ({drawn_depth} m)"
    );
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

#[test]
fn night_lights_the_city() {
    let mut game = racing(TimeOfDay::Night, Access::default());
    game.check("city_racer_night", AREA);
    let counts = game.racer.scene().counts();
    // Street lamps and headlights light the scene; tail lights glow.
    assert!(counts.lights > 3, "{} lights", counts.lights);
    assert!(counts.sprites > 0);
}

#[test]
fn dusk_and_rain() {
    let mut dusk = racing(TimeOfDay::Dusk, Access::default());
    dusk.check("city_racer_dusk", AREA);
    let mut rain = racing(TimeOfDay::Rain, Access::default());
    rain.check("city_racer_rain", AREA);
    // Rain falls as streaks.
    assert!(rain.racer.scene().counts().streaks > 150);
}

#[test]
fn a_crash_throws_sparks() {
    let mut game = crash(TimeOfDay::Day);
    let particles = game.racer.effects().particles();
    assert!(
        particles
            .iter()
            .any(|particle| particle.kind == racer::effects::Kind::Spark),
        "no sparks"
    );
    assert!(game.racer.effects().shake() > 0.0, "the camera shakes");
    game.check("city_racer_sparks", AREA);
}

#[test]
fn a_drift_leaves_smoke_and_skid_marks() {
    let mut game = drift(TimeOfDay::Day);
    let effects = game.racer.effects();
    assert!(
        effects
            .particles()
            .iter()
            .any(|particle| particle.kind == racer::effects::Kind::Smoke),
        "no smoke"
    );
    assert!(!effects.skids().is_empty(), "no skid marks");
    game.check("city_racer_drift", AREA);
    assert!(game.racer.scene().counts().skids > 0);
}

#[test]
fn a_billboard_close_up_is_text() {
    let mut game = billboard(AREA);
    game.check("city_racer_billboard", AREA);
    let surfaces = game.racer.scene().surfaces().stats();
    assert!(surfaces.surfaces >= 1);
    assert!(
        surfaces.text_cells > 100,
        "{} cells as text",
        surfaces.text_cells
    );
}

#[test]
fn high_contrast_tells_cars_apart() {
    let mut game = racing(
        TimeOfDay::Day,
        Access {
            high_contrast: true,
            reduced_motion: false,
        },
    );
    game.check("city_racer_high_contrast", AREA);
}

/// The same crash and the same slide make the same particles, skid marks and shake.
#[test]
fn particles_are_deterministic() {
    let digests = |make: fn(TimeOfDay) -> Game| {
        let mut game = make(TimeOfDay::Day);
        let mut digests = Vec::new();
        for _ in 0..20 {
            game.run(1);
            digests.push(game.racer.effects().digest());
        }
        (digests, game.racer.effects().particles().len())
    };
    for make in [crash as fn(TimeOfDay) -> Game, drift] {
        let (first, alive) = digests(make);
        let (second, _) = digests(make);
        assert_eq!(first, second);
        assert!(alive > 0 || first.windows(2).any(|pair| pair[0] != pair[1]));
    }
}

/// Reduced motion: no shake, no widening field of view, fewer particles.
#[test]
fn reduced_motion_calms_the_view() {
    let reduced = Access {
        high_contrast: false,
        reduced_motion: true,
    };
    let mut full = Game::kitty(free_roam());
    let mut calm = Game::kitty(Options {
        access: reduced,
        ..free_roam()
    });
    for game in [&mut full, &mut calm] {
        let building = game.racer.world().city().buildings[0].clone();
        let center = building.footprint.center();
        let start = Vec2::new(building.footprint.min.x - 14.0, center.z);
        game.racer.world_mut().place_car(PLAYER, start, 0.0, 20.0);
        game.racer.snap_camera();
        game.press(KeyCode::Char('w'));
        game.run(12);
    }
    assert!(full.racer.effects().shake() > 0.0);
    assert!(full.racer.camera_shake() > 0.0);
    assert!(calm.racer.effects().shake().abs() < f64::EPSILON);
    assert!(calm.racer.camera_shake().abs() < f64::EPSILON);
    let (many, few) = (
        full.racer.effects().particles().len(),
        calm.racer.effects().particles().len(),
    );
    assert!(few * 2 < many, "{few} of {many}");
    // At speed down a long road: the full view widens and streaks, the calm one does neither.
    let mut full = cruising(Access::default());
    let mut calm = cruising(reduced);
    for game in [&full, &calm] {
        let speed = game.racer.world().player().forward_speed();
        assert!(speed > 36.0, "{speed} m/s");
    }
    assert!(
        full.racer.chase_fov() > CHASE_FOV + 0.1,
        "{}",
        full.racer.chase_fov()
    );
    assert!((calm.racer.chase_fov() - CHASE_FOV).abs() < 1e-9);
    assert!(full.racer.speed_lines(40.0) > 0.5);
    assert!(calm.racer.speed_lines(40.0).abs() < f64::EPSILON);
    // And the frames show it: the same moment, drawn differently.
    let (a, b) = (render(&mut full, AREA), render(&mut calm, AREA));
    assert_ne!(a, b);
}

/// Free roam with `access` at 42 m/s and the throttle held, a little way down the longest
/// road, after half a second.
fn cruising(access: Access) -> Game {
    let mut game = Game::kitty(Options {
        access,
        ..free_roam()
    });
    let city = game.racer.world().city();
    let road = city
        .roads
        .iter()
        .max_by(|a, b| a.start.distance(a.end).total_cmp(&b.start.distance(b.end)))
        .expect("a road")
        .clone();
    let along = (road.end - road.start).normalized();
    let lane = city.config.lane_width;
    let start = road.start + along * 12.0 - along.perp() * (lane * 0.5);
    game.racer
        .world_mut()
        .place_car(PLAYER, start, along.angle(), 42.0);
    game.racer.snap_camera();
    game.press(KeyCode::Char('w'));
    game.run(10);
    game
}

#[test]
fn the_time_key_cycles_the_look() {
    let mut game = Game::kitty(free_roam());
    for time in [
        TimeOfDay::Dusk,
        TimeOfDay::Night,
        TimeOfDay::Rain,
        TimeOfDay::Cycle,
        TimeOfDay::Day,
    ] {
        game.press(KeyCode::Char('t'));
        assert_eq!(game.racer.options().time, time);
    }
    // The start screen sets the time and the accessibility options too.
    let mut start = Game::new(Racer::new(Options::default()));
    for _ in 0..5 {
        start.press(KeyCode::Down);
    }
    start.press(KeyCode::Right);
    assert_eq!(start.racer.options().time, TimeOfDay::Dusk);
    start.press(KeyCode::Down);
    start.press(KeyCode::Enter);
    assert!(start.racer.options().access.high_contrast);
    start.press(KeyCode::Down);
    start.press(KeyCode::Right);
    assert!(start.racer.options().access.reduced_motion);
    assert_eq!(start.racer.screen(), Screen::Start);
}

/// Frame time at 200 x 60 and 120 x 40 (rendering, painting the cells, the HUD and minimap)
/// and the bytes a terminal writes per frame, driving down the city at speed: by day in each
/// palette and output option, at night with the handbrake pulled now and then (smoke, skid
/// marks) and in the rain; with `RACER_METRICS=size`, larger terminals and the
/// full-resolution view at two densities, by day and at night. Run in release:
/// `cargo test --release -p bmux_tui_components --features raster3d,plane,progress-bar,dialog,menu,bar-chart,sparkline --test city_racer_frames racer_frame_metrics -- --ignored --nocapture`.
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
    let night = Options {
        time: TimeOfDay::Night,
        ..Options::default()
    };
    let variants: [(&str, Options); 13] = [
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
        ("night, quantize 4 (the default)", night),
        (
            "rain, quantize 4 (the default)",
            Options {
                time: TimeOfDay::Rain,
                ..Options::default()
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
        // its image, over the same cells, by day and at night.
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
        measure(
            "night, pixels 8x16",
            night,
            Rect::new(0, 0, 200, 60),
            Some([8, 16]),
        );
    }
}

/// Drive down the city at speed (steering with the scripted driver; at night pulling the
/// handbrake for a quarter of a second every two seconds) and time 144 frames at `area` after
/// 16 warm-up frames; with `pixels`, prepare frames for a pixel presenter drawn at that
/// density instead of drawing them through a terminal.
#[allow(clippy::too_many_lines)] // The scripted drive, its timings and its report.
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
    let mut particles = Vec::new();
    let mut sprites = Vec::new();
    let mut lights = Vec::new();
    let slides = options.time == TimeOfDay::Night;
    for frame in 0..160 {
        if slides && frame % 60 == 30 {
            game.press(KeyCode::Space);
        }
        if slides && frame % 60 == 38 {
            game.release(KeyCode::Space);
        }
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
            let counts = game.racer.scene().counts();
            particles.push(game.racer.effects().particles().len());
            sprites.push(counts.sprites + counts.streaks);
            lights.push(counts.lights);
        }
    }
    particles.sort_unstable();
    sprites.sort_unstable();
    lights.sort_unstable();
    let median = |values: &mut Vec<Duration>| {
        values.sort_unstable();
        values[values.len() / 2].as_secs_f64() * 1000.0
    };
    bytes.sort_unstable();
    let counts = game.racer.scene().counts();
    println!(
        "racer {}x{}, {name}: render {:.2} ms, paint {:.2} ms, hud {:.2} ms, whole draw {:.2} ms; bytes per frame median {} (p90 {}, max {}); statics {} of {} ({} far), cars {}, triangles {} rasterized of {} submitted, pixels {}; static triangles {}; particles median {} max {}, sprites and streaks median {}, lights median {}",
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
        particles[particles.len() / 2],
        particles[particles.len() - 1],
        sprites[sprites.len() / 2],
        lights[lights.len() / 2],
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

/// Frames as images to look at: day and night at 80 x 24, 120 x 40 and 200 x 60, and the
/// other looks and moments at 120 x 40, written as PNGs into `CITY_RACER_IMAGES` (default
/// `/private/tmp/city_racer`).
#[test]
#[ignore = "writes images to look at"]
fn racer_images() {
    let dir =
        std::env::var("CITY_RACER_IMAGES").unwrap_or_else(|_| "/private/tmp/city_racer".to_owned());
    let dir = std::path::Path::new(&dir);
    let sizes = [
        Rect::new(0, 0, 80, 24),
        Rect::new(0, 0, 120, 40),
        Rect::new(0, 0, 200, 60),
    ];
    for time in [TimeOfDay::Day, TimeOfDay::Night] {
        for area in sizes {
            let mut game = racing(time, Access::default());
            let buffer = render(&mut game, area);
            images::write_png(
                &buffer,
                &dir.join(format!(
                    "{}_{}x{}.png",
                    time.label(),
                    area.width,
                    area.height
                )),
            );
        }
    }
    let area = Rect::new(0, 0, 120, 40);
    let shots: Vec<(&str, Game)> = vec![
        ("dusk", racing(TimeOfDay::Dusk, Access::default())),
        ("rain", racing(TimeOfDay::Rain, Access::default())),
        (
            "contrast",
            racing(
                TimeOfDay::Day,
                Access {
                    high_contrast: true,
                    reduced_motion: false,
                },
            ),
        ),
        (
            "contrast_night",
            racing(
                TimeOfDay::Night,
                Access {
                    high_contrast: true,
                    reduced_motion: false,
                },
            ),
        ),
        ("crash", crash(TimeOfDay::Day)),
        ("crash_night", crash(TimeOfDay::Night)),
        ("drift", drift(TimeOfDay::Day)),
        ("drift_night", drift(TimeOfDay::Night)),
        ("billboard", billboard(area)),
        ("board_60m", approaching_board(60.0)),
        ("board_35m", approaching_board(35.0)),
        ("start", Game::new(Racer::new(Options::default()))),
    ];
    for (name, mut game) in shots {
        let buffer = render(&mut game, area);
        images::write_png(&buffer, &dir.join(format!("{name}_120x40.png")));
    }
    // The ghost of the best lap, ahead in the second lap.
    if let Some(mut game) = ghost_lap() {
        let buffer = render(&mut game, area);
        images::write_png(&buffer, &dir.join("ghost_120x40.png"));
    }
    // The view a pixel presenter shows (8 x 16 pixels per cell), in each look.
    let pixels: Vec<(&str, Game)> = vec![
        ("day", racing(TimeOfDay::Day, Access::default())),
        ("night", racing(TimeOfDay::Night, Access::default())),
        ("rain", racing(TimeOfDay::Rain, Access::default())),
        ("crash_night", crash(TimeOfDay::Night)),
        ("drift_night", drift(TimeOfDay::Night)),
        ("board_35m", approaching_board(35.0)),
        ("billboard", billboard(area)),
    ];
    for (name, mut game) in pixels {
        write_pixel_view(
            &mut game,
            area,
            &dir.join(format!("{name}_pixels_120x40.png")),
        );
    }
}

/// Prepare a frame of `game` at `area` for a presenter that draws pictures and write the
/// image of the view it stages to `path`.
fn write_pixel_view(game: &mut Game, area: Rect, path: &std::path::Path) {
    use bmux_tui::damage::Damage;
    use bmux_tui::image::{ImagePayload, ImagePixelFormat};
    use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
    use bmux_tui::presentation::PresentationState;

    let mut state = PresentationState::new(area);
    state.set_picture_capabilities(PictureCapabilities::native(NativeProjections::Projective));
    let racer = &mut game.racer;
    let prepared = state
        .prepare(Damage::Full, |cx| racer.render(cx, area))
        .expect("a frame");
    if let Some(ImagePayload::Pixels {
        bytes,
        width,
        height,
        format: ImagePixelFormat::Rgba8Opaque,
    }) = game.racer.scene().image()
    {
        // Where the image is occluded by legible board text, the cells show.
        let width = usize::try_from(*width).expect("small");
        let mut rgb: Vec<u8> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[red, green, blue, _]| [red, green, blue])
            .collect();
        let [dx, dy] = racer::app::PIXEL_DENSITY;
        images::paint_cells_over(
            &mut rgb,
            width,
            prepared.buffer(),
            game.racer.scene().surfaces().text_runs(),
            [usize::from(dx), usize::from(dy)],
        );
        images::write_rgb_png(width, usize::try_from(*height).expect("small"), &rgb, path);
    }
}

/// A two-lap race driven by the scripted driver into its second lap, then braking until the
/// best lap's ghost (which started its lap from a standstill, so it trails) passes and is
/// ahead in view (`None` if it never is).
fn ghost_lap() -> Option<Game> {
    let mut game = Game::kitty(Options {
        rivals: 0,
        laps: 2,
        ..Options::default()
    });
    let codes = [KeyCode::Up, KeyCode::Down, KeyCode::Left, KeyCode::Right];
    let mut held = [false; 4];
    let mut stuck = 0;
    for _ in 0..(4 * 60 * 20) {
        let world = game.racer.world();
        let race = world.race()?;
        let second = race.racers[0].laps == 1;
        let braking = world.player().forward_speed() > 1.0;
        stuck = if race.is_live() && !second && world.player().speed() < 0.5 {
            stuck + 1
        } else {
            0
        };
        if stuck > 40 {
            game.press(KeyCode::Char('r'));
            game.release(KeyCode::Char('r'));
            stuck = 0;
        }
        let mut wanted = wanted_keys(&game.racer);
        if second {
            wanted[0] = false;
            wanted[1] = braking;
        }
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
        let world = game.racer.world();
        let player = world.player();
        if second && let Some((pos, _)) = world.race()?.ghost_at(world.tick()) {
            let ahead = (pos - player.pos).dot(Vec2::from_angle(player.heading));
            if ahead > 8.0 && pos.distance(player.pos) < 22.0 {
                return Some(game);
            }
        }
    }
    None
}

/// The best lap's ghost is a screen door: drawn alone on an empty road, it writes only the
/// pixels whose 4 x 4 Bayer threshold lies below its coverage (7 of every 16), so the road
/// shows through the rest.
#[test]
fn the_ghost_is_a_screen_door() {
    const BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    let game = Game::kitty(free_roam());
    let racer = &game.racer;
    let city = racer.world().city();
    let road = city
        .roads
        .iter()
        .max_by(|a, b| a.start.distance(a.end).total_cmp(&b.start.distance(b.end)))
        .expect("a road");
    let along = (road.end - road.start).normalized();
    let pose = Pose {
        pos: road.start + along * 30.0,
        heading: along.angle(),
        speed: 0.0,
    };
    let camera =
        bmux_tui_components::world::Camera::new(pose.point(-7.0, 2.5), pose.point(0.0, 0.5))
            .fov(50.0_f64.to_radians())
            .clip(racer::camera::NEAR, racer::camera::FAR);
    let look = racer::look::look(TimeOfDay::Day, 0);
    let mut scene = Scene3d::new(city, None, &[]);
    scene.keep_frames();
    let mut draw = |ghost: Option<Pose>| {
        let mut buffer = Buffer::empty(AREA);
        let mut frame = Frame::new(&mut buffer);
        let input = FrameInput {
            city,
            tick: 0,
            alpha: 0.0,
            cells: AREA.size(),
            camera: &camera,
            cars: &[],
            extras: Extras {
                next_gate: None,
                ghost,
            },
            look: &look,
            access: Access::default(),
            effects: None,
            boards: None,
        };
        scene.draw(&mut PaintCx::new(&mut frame), &input, &Showing::default());
        scene.frame().expect("a kept frame").clone()
    };
    let (empty, ghosted) = (draw(None), draw(Some(pose)));
    let size = ghosted.pixels();
    let mut levels = [0_usize; 16];
    for y in 0..size.height {
        for x in 0..size.width {
            if ghosted.depth(x, y) != empty.depth(x, y) {
                levels[usize::from(BAYER[usize::from(y % 4)][usize::from(x % 4)])] += 1;
            }
        }
    }
    let written: usize = levels.iter().sum();
    assert!(written > 100, "{written} pixels");
    assert!(levels[..7].iter().all(|&count| count > 0), "{levels:?}");
    assert!(levels[7..].iter().all(|&count| count == 0), "{levels:?}");
}
