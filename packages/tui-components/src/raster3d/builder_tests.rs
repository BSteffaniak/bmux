//! Tests of [`Raster3d`]: what it chooses and says, what it draws, and what stands in.

use std::sync::{Arc, Mutex};

use bmux_color::Rgb;
use bmux_render_policy::Settings;
use bmux_tui::buffer::Buffer;
use bmux_tui::capabilities::{GlyphSupport, TerminalColorDepth, TerminalGlyphs, TerminalGraphics};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::image::{ImageContribution, ImageKey, ImagePayload, ImagePixelFormat};
use bmux_tui::paint::PaintCx;

use super::golden_tests::scene;
use super::*;

const CELLS: Size = Size::new(24, 8);

fn recorded(seed: u64, density: [u16; 2]) -> Arc<SceneList> {
    let mut recorder = Recorder::new();
    scene(seed, CELLS, density).record(&mut recorder);
    recorder.finish()
}

/// A terminal that draws every glyph and has every protocol.
const EVERYTHING: TargetCapabilities = TargetCapabilities {
    glyphs: TerminalGlyphs::ALL,
    graphics: TerminalGraphics {
        presenter: false,
        kitty: true,
        sixel: true,
        iterm2: true,
        cell: Some([10, 20]),
    },
    ..TargetCapabilities::TRUE_COLOR
};

fn output(builder: Raster3dBuilder, target: &TargetCapabilities) -> Output {
    builder.build(target).expect("built").output()
}

#[test]
fn outputs_are_the_first_the_target_shows() {
    let plain = TargetCapabilities::TRUE_COLOR;
    let half = Output::Cells(CellEncoding::HalfBlocks);
    let octants = Output::Cells(CellEncoding::Octants);
    // Nothing is known: half blocks, whatever is asked for.
    assert_eq!(output(Raster3d::builder(), &plain), half);
    for asked in [octants, Output::Kitty, Output::Presenter, Output::AutoCells] {
        assert_eq!(output(Raster3d::builder().output(asked), &plain), half);
    }
    // Image protocols only when asked for.
    assert_eq!(output(Raster3d::builder(), &EVERYTHING), octants);
    for asked in [Output::Kitty, Output::Sixel, Output::Iterm2] {
        assert_eq!(
            output(Raster3d::builder().output(asked), &EVERYTHING),
            asked
        );
    }
    let mut window = EVERYTHING;
    window.graphics.presenter = true;
    assert_eq!(output(Raster3d::builder(), &window), Output::Presenter);
    // Any way to show pixels, the best first, else what Auto comes to.
    let pixels = || {
        Raster3d::builder()
            .output(Output::Pixels)
            .or_output(Output::Auto)
    };
    let mut target = window;
    assert_eq!(output(pixels(), &target), Output::Presenter);
    target.graphics.presenter = false;
    assert_eq!(output(pixels(), &target), Output::Kitty);
    target.graphics.kitty = false;
    assert_eq!(output(pixels(), &target), Output::Sixel);
    target.graphics.sixel = false;
    assert_eq!(output(pixels(), &target), Output::Iterm2);
    target.graphics.iterm2 = false;
    assert_eq!(output(pixels(), &target), octants);
    // Auto says what it passed over.
    let report = Raster3d::builder().build(&EVERYTHING).expect("built");
    let text = report.report().to_string();
    for name in ["kitty", "sixel", "iterm2"] {
        let passed = format!("not {name}: it sends a whole image every frame");
        assert!(text.contains(&passed), "{text}");
    }
    // Likely glyphs: when asked for, not unasked.
    let mut likely = plain;
    likely.glyphs.octants = GlyphSupport::Likely;
    likely.glyphs.quadrants = GlyphSupport::Drawn;
    let quadrants = Output::Cells(CellEncoding::Quadrants);
    assert_eq!(output(Raster3d::builder(), &likely), quadrants);
    assert_eq!(
        output(Raster3d::builder().output(octants), &likely),
        octants
    );
    // In order, and each refusal is told.
    let raster = Raster3d::builder()
        .output(Output::Sixel)
        .or_output(Output::Cells(CellEncoding::Sextants))
        .or_output(quadrants)
        .or_output(half)
        .build(&likely)
        .expect("built");
    assert_eq!(raster.output(), quadrants);
    let report = raster.report();
    let choice = report.choice("output").expect("decided");
    let rejected: Vec<&str> = choice
        .rejected
        .iter()
        .map(|no| no.option.as_str())
        .collect();
    assert_eq!(rejected, ["sixel", "sextants"]);
    let text = report.to_string();
    assert!(text.contains("output: quadrants (asked for)"), "{text}");
    assert!(
        text.contains("not sixel: the target does not have sixels"),
        "{text}"
    );
    for output in [
        Output::Auto,
        Output::Pixels,
        Output::AutoCells,
        octants,
        Output::Iterm2,
    ] {
        assert_eq!(Output::parse(output.name()), Some(output));
    }
}

#[test]
fn palettes_are_what_the_target_has() {
    let palette = |colors: TerminalColorDepth| {
        let target = TargetCapabilities::TRUE_COLOR.colors(colors);
        let raster = Raster3d::builder().build(&target).expect("built");
        raster.cell_options().paint.palette
    };
    assert_eq!(palette(TerminalColorDepth::TrueColor), Palette::TrueColor);
    let xterm = Palette::Xterm256 { dither: false };
    assert_eq!(palette(TerminalColorDepth::Ansi256), xterm);
    assert_eq!(palette(TerminalColorDepth::Ansi16), Palette::Ansi16);
    let target = TargetCapabilities::TRUE_COLOR.colors(TerminalColorDepth::Ansi16);
    let raster = Raster3d::builder()
        .palette(xterm)
        .build(&target)
        .expect("built");
    assert_eq!(raster.cell_options().paint.palette, xterm);
    let report = raster.report();
    let why = &report.choice("palette").expect("decided").why;
    assert_eq!(why, "asked for, though the target has 16 colours");
}

/// Unless told otherwise it draws what the backend does by itself: half blocks.
#[test]
fn the_default_is_the_backends_half_blocks() {
    let mut raster = Raster3d::builder()
        .build(&TargetCapabilities::TRUE_COLOR)
        .expect("built");
    let mut backend = CpuBackend::new();
    for seed in 0..6 {
        let drawn = raster
            .draw(|density| recorded(seed, density))
            .expect("drawn");
        let spec = RenderSpec::new().cells(CellOptions::new());
        let expected = backend
            .render(&recorded(seed, [1, 2]), &spec)
            .expect("drawn");
        assert_eq!(drawn.cells(), expected.cells());
        assert_eq!(drawn.stats(), expected.stats());
        assert!(drawn.image().is_none());
    }
}

#[test]
fn supersampling_takes_samples_and_keeps_the_view() {
    for (count, samples) in [
        (1, [1, 1]),
        (2, [1, 2]),
        (4, [2, 2]),
        (8, [2, 4]),
        (16, [4, 4]),
    ] {
        let mut raster = Raster3d::builder()
            .output(Output::Cells(CellEncoding::Sextants))
            .supersample(count)
            .build(&EVERYTHING)
            .expect("built");
        assert_eq!(raster.densities().collect::<Vec<_>>(), [[2, 3]]);
        let drawn = raster.draw(|density| recorded(3, density)).expect("drawn");
        let options = CellOptions::new().encoding(CellEncoding::Sextants);
        let spec = RenderSpec::new().cells(options).samples(samples);
        let expected = CpuBackend::new().render(&recorded(3, [2, 3]), &spec);
        assert_eq!(drawn.cells(), expected.expect("drawn").cells());
    }
    let built = Raster3d::builder().supersample(3).build(&EVERYTHING);
    assert_eq!(built.expect_err("three"), BuildError::Supersample(3));
}

/// The number of colours goes with the image, to whoever writes it.
#[test]
fn sixel_colours_travel_in_the_images_key() {
    let area = Rect::new(0, 0, CELLS.width, CELLS.height);
    for asked in [None, Some(16), Some(256)] {
        let mut builder = Raster3d::builder().output(Output::Sixel);
        if let Some(colors) = asked {
            builder = builder.sixel_colors(colors);
        }
        let mut raster = builder.build(&EVERYTHING).expect("built");
        let drawn = raster
            .draw(|density| recorded(1, density))
            .expect("a frame");
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        drawn.paint(&mut PaintCx::new(&mut frame), area, &ImageKey::new("view"));
        let [ImageContribution::Present(image)] = frame.images() else {
            panic!("one image");
        };
        assert_eq!(image.key, ImageKey::new("view").with_colors(asked));
        // A key that says so itself keeps its number, unless the builder has one.
        let own = drawn.key(ImageKey::new("own").with_colors(Some(64)));
        assert_eq!(own.colors(), asked.or(Some(64)));
    }
}

/// An image comes with cells for those who see no pixels, each drawn at its own density.
#[test]
fn images_have_cells_under_them() {
    for (under, density) in [
        (CellEncoding::HalfBlocks, None),
        (CellEncoding::Octants, Some([16, 32])),
        (CellEncoding::Sextants, Some([9, 19])),
    ] {
        let mut builder = Raster3d::builder()
            .output(Output::Kitty)
            .or_output(Output::Cells(under))
            .supersample(2);
        if let Some(density) = density {
            builder = builder.density(density);
        }
        let mut raster = builder.build(&EVERYTHING).expect("built");
        assert_eq!(raster.output(), Output::Kitty);
        let image = density.unwrap_or([8, 16]);
        let mut asked = Vec::new();
        let drawn = raster
            .draw(|density| {
                asked.push(density);
                recorded(2, density)
            })
            .expect("drawn");
        assert_eq!(asked, [under.density(), image]);
        let spec = RenderSpec::new()
            .image(ImagePixelFormat::Rgba8)
            .samples([1, 2]);
        let expected = CpuBackend::new().render(&recorded(2, image), &spec);
        assert_eq!(drawn.image(), expected.expect("drawn").image());
        assert_eq!(drawn.cells().expect("always").encoding(), under);

        let area = Rect::new(0, 0, CELLS.width, CELLS.height);
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        drawn.paint(&mut PaintCx::new(&mut frame), area, &ImageKey::new("view"));
        assert_eq!(frame.images().len(), 1);
    }
}

/// Cells may be taken from the image: the pixel in the middle of each part, with its tag and
/// depth, while the scene is drawn only once. Previews leave no trace in what is held.
#[test]
fn cells_can_be_taken_from_the_image() {
    for (under, density, samples) in [
        (CellEncoding::HalfBlocks, [5, 10], 1),
        (CellEncoding::HalfBlocks, [3, 6], 4),
        (CellEncoding::Octants, [8, 16], 1),
    ] {
        let raster = || {
            Raster3d::builder()
                .output(Output::Kitty)
                .or_output(Output::Cells(under))
                .density(density)
                .supersample(samples)
                .hold(9)
                .keep_pixels(true)
                .cells_from_image(true)
                .build(&EVERYTHING)
                .expect("built")
        };
        let (mut taken, mut quiet) = (raster(), raster());
        for seed in 0..4 {
            let mut asked = Vec::new();
            let drawn = taken
                .draw(|density| {
                    asked.push(density);
                    recorded(seed, density)
                })
                .expect("drawn");
            assert_eq!(asked, [density], "drawn once");
            let Some(ImagePayload::Pixels { bytes, width, .. }) = drawn.image() else {
                panic!("an image");
            };
            let pixels = drawn.pixels().expect("kept");
            let parts = under.density();
            assert_eq!(
                pixels.pixels(),
                Size::new(CELLS.width * parts[0], CELLS.height * parts[1])
            );
            let width = usize::try_from(*width).expect("small");
            for y in 0..pixels.pixels().height {
                for x in 0..pixels.pixels().width {
                    let [at_x, at_y] = [(x, 0), (y, 1)].map(|(part, axis)| {
                        let (part, size) = (usize::from(part), usize::from(density[axis]));
                        (2 * part + 1) * size / (2 * usize::from(parts[axis]))
                    });
                    let shown = &bytes[(at_y * width + at_x) * 4..][..3];
                    let color = Rgb::new(shown[0], shown[1], shown[2]);
                    assert_eq!(pixels.pixel(x, y), Some(color), "{x}, {y}");
                }
            }
            assert_eq!(drawn.cells().expect("always").encoding(), under);
            let expected = quiet.draw(|density| recorded(seed, density));
            assert_eq!(drawn.cells(), expected.expect("drawn").cells());
            // A glimpse of something else.
            let glimpse = taken.preview(|density| recorded(seed + 7, density));
            assert!(glimpse.expect("drawn").cells().is_some());
        }
    }
}

/// What a [`Flaky`] backend did.
#[derive(Debug, Default)]
struct Log {
    submitted: u64,
    collected: u64,
}

/// A backend that says it is a GPU, and fails when told to.
#[derive(Debug)]
struct Flaky {
    cpu: CpuBackend,
    log: Arc<Mutex<Log>>,
    refuses: bool,
    loses: Option<u64>,
}

impl RenderBackend for Flaky {
    fn info(&self) -> BackendInfo {
        let mut info = self.cpu.info();
        info.gpu = true;
        info
    }

    fn supports(&self, spec: &RenderSpec) -> Result<(), RenderError> {
        self.cpu.supports(spec)
    }

    fn submit(&mut self, scene: &Arc<SceneList>, spec: &RenderSpec) -> Result<Ticket, RenderError> {
        if self.refuses {
            return Err(RenderError::Unsupported("anything".to_owned()));
        }
        self.log.lock().expect("log").submitted += 1;
        self.cpu.submit(scene, spec)
    }

    fn collect(&mut self, ticket: Ticket, wait: Wait) -> Result<Option<Rendered>, RenderError> {
        let mut log = self.log.lock().expect("log");
        log.collected += 1;
        if self.loses == Some(log.collected) {
            return Err(RenderError::DeviceLost("gone".to_owned()));
        }
        drop(log);
        self.cpu.collect(ticket, wait)
    }
}

/// Gives one [`Flaky`] backend.
struct Provider(Mutex<Option<Flaky>>);

impl BackendProvider for Provider {
    fn provide(&self, _: &BackendRequest) -> Result<Provided, RenderError> {
        let backend = self.0.lock().expect("one").take().expect("asked once");
        Ok(Provided {
            backend: Box::new(backend),
            why: "a test".to_owned(),
            rejected: Vec::new(),
        })
    }
}

fn flaky(refuses: bool, loses: Option<u64>) -> (Raster3dBuilder, Arc<Mutex<Log>>) {
    let log = Arc::new(Mutex::new(Log::default()));
    let backend = Flaky {
        cpu: CpuBackend::new(),
        log: Arc::clone(&log),
        refuses,
        loses,
    };
    let provider = Provider(Mutex::new(Some(backend)));
    (Raster3d::builder().provider(provider), log)
}

fn expected(seed: u64) -> Arc<CellFrame> {
    let spec = RenderSpec::new().cells(CellOptions::new());
    let drawn = CpuBackend::new().render(&recorded(seed, [1, 2]), &spec);
    Arc::clone(drawn.expect("drawn").cells().expect("asked for"))
}

#[test]
fn the_cpu_stands_in_for_what_fails() {
    let target = TargetCapabilities::TRUE_COLOR;
    for (refuses, loses, failed) in [(true, None, 4), (false, Some(2), 1)] {
        let (builder, _) = flaky(refuses, loses);
        let mut raster = builder.build(&target).expect("built");
        for seed in 0..4 {
            let drawn = raster
                .draw(|density| recorded(seed, density))
                .expect("drawn");
            assert_eq!(drawn.cells(), Some(&expected(seed)), "frame {seed}");
        }
        let (why, frames) = raster.report().fell_back.expect("told");
        assert_eq!(frames, failed, "{why}");

        let (builder, _) = flaky(refuses, loses);
        let mut raster = builder
            .fallback(Fallback::Fail)
            .build(&target)
            .expect("built");
        let failures = (0..4)
            .filter(|&seed| raster.draw(|density| recorded(seed, density)).is_err())
            .count();
        assert_eq!(u64::try_from(failures), Ok(failed));
        assert_eq!(raster.report().fell_back, None);
    }
}

/// With a latency each frame is an earlier one, the first shown twice; all come out at the end.
#[test]
fn late_frames_come_in_order() {
    let (builder, log) = flaky(false, None);
    let mut raster = builder
        .frame_latency(2)
        .build(&TargetCapabilities::TRUE_COLOR)
        .expect("built");
    for (seed, shown) in [0, 0, 0, 1, 2].into_iter().enumerate() {
        let seed = u64::try_from(seed).expect("small");
        let drawn = raster
            .draw(|density| recorded(seed, density))
            .expect("drawn");
        assert_eq!(drawn.cells(), Some(&expected(shown)), "frame {seed}");
    }
    {
        let log = log.lock().expect("log");
        assert_eq!((log.submitted, log.collected), (5, 3));
    }
    let newest = raster.settle().expect("drawn").expect("some");
    assert_eq!(newest.cells(), Some(&expected(4)));
    assert!(raster.settle().expect("nothing").is_none());

    // The CPU is never late.
    let mut raster = Raster3d::builder()
        .frame_latency(2)
        .build(&TargetCapabilities::TRUE_COLOR)
        .expect("built");
    for seed in 0..3 {
        let drawn = raster
            .draw(|density| recorded(seed, density))
            .expect("drawn");
        assert_eq!(drawn.cells(), Some(&expected(seed)));
    }
}

#[test]
fn the_cpu_provider_says_why() {
    let target = TargetCapabilities::TRUE_COLOR;
    let build = |backend: Backend, setting: Option<bmux_render_policy::Backend>, fallback| {
        let mut settings = Settings::default();
        if let Some(backend) = setting {
            settings.backend.value = backend;
        }
        Raster3d::builder()
            .backend(backend)
            .settings(settings)
            .fallback(fallback)
            .build(&target)
    };
    let choice = |raster: Raster3d| raster.report().choice("backend").expect("decided").clone();
    let auto = choice(build(Backend::Auto, None, Fallback::Fail).expect("built"));
    assert_eq!(auto.rejected[0].option, "GPU");
    let asked = choice(build(Backend::CPU, None, Fallback::Fail).expect("built"));
    assert_eq!(asked.rejected, []);
    let gpu = Backend::Gpu(None);
    assert!(build(gpu.clone(), None, Fallback::Cpu).is_ok());
    for (backend, setting) in [
        (gpu, None),
        (Backend::Auto, Some(bmux_render_policy::Backend::Gpu)),
    ] {
        let refused = build(backend, setting, Fallback::Fail);
        assert!(matches!(refused, Err(BuildError::Backend(_))));
    }
}
