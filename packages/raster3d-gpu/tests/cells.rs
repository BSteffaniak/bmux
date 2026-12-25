//! Cells made on the GPU against `CellEncoder`'s, bit for bit, whole and as changes. As
//! `conformance.rs`'s tests, these need a software Vulkan driver.

mod support;

use std::sync::Arc;
use std::time::Duration;

use bmux_color::Rgb;
use bmux_gpu::{GpuContext, wgpu};
use bmux_raster3d_gpu::{CellStream, CellTicket, DrawnSamples, GpuBackend, GpuCells};
use bmux_tui::geometry::Size;
use bmux_tui::image::{ImagePayload, ImagePixelFormat};
use bmux_tui_components::raster3d::{
    CellEncoder, CellEncoding, CellFrame, CellOptions, ColorHold, Dither, DrawnView, FrameBuffer,
    PaintOptions, Palette, Recorder, RenderBackend, RenderError, RenderSpec, SceneList, Wait,
};
use support::{Seeded, context};
use wgpu::util::DeviceExt as _;

const LONG: Duration = Duration::from_secs(60);

/// A drawn view on the CPU.
#[derive(Clone)]
struct Picture {
    cells: Size,
    encoding: CellEncoding,
    samples: [u16; 2],
    colors: Vec<u32>,
    tags: Vec<u32>,
}

fn opaque(color: u32) -> u32 {
    color | 0xff00_0000
}

impl Picture {
    fn new(cells: Size, encoding: CellEncoding, samples: [u16; 2]) -> Self {
        let mut picture = Self {
            cells,
            encoding,
            samples,
            colors: Vec::new(),
            tags: Vec::new(),
        };
        let [width, height] = picture.size();
        picture.colors.resize(width * height, opaque(0));
        picture.tags.resize(width * height, 0);
        picture
    }

    /// Samples of a cell, across and down.
    fn cell(&self) -> [usize; 2] {
        let density = self.encoding.density();
        [0, 1].map(|k| usize::from(density[k]) * usize::from(self.samples[k]))
    }

    fn size(&self) -> [usize; 2] {
        let [width, height] = self.cell();
        [
            usize::from(self.cells.width) * width,
            usize::from(self.cells.height) * height,
        ]
    }

    /// Fill cell `number` with what makes encoders differ: noise, a few colours, extremes (whose
    /// patterns tie), nearly one colour, one colour (an empty cell), two halves.
    fn fill(&mut self, number: usize, random: &mut Seeded) {
        let columns = usize::from(self.cells.width);
        let [width, height] = self.cell();
        let stride = self.size()[0];
        let start = number / columns * height * stride + number % columns * width;
        let kind = random.below(6);
        let mut color = || opaque(random.color_word());
        let colors = [color(), color(), color()];
        let tag = random.below(5);
        for y in 0..height {
            for x in 0..width {
                self.colors[start + y * stride + x] = match kind {
                    0 => opaque(random.color_word()),
                    1 => colors[random.below(3) as usize],
                    2 => [0xff00_0000, 0xffff_ffff][random.below(2) as usize],
                    3 => opaque((colors[0] & 0x007f_7f7f) + random.below(3)),
                    4 => colors[0],
                    _ => colors[usize::from(y * 2 < height)],
                };
                self.tags[start + y * stride + x] = match tag {
                    0 => 0,
                    1 => random.below(4),
                    2 => u32::MAX,
                    _ => tag + u32::from(y * 2 < height),
                };
            }
        }
    }

    fn random(mut self, random: &mut Seeded) -> Self {
        for number in 0..usize::from(self.cells.width) * usize::from(self.cells.height) {
            self.fill(number, random);
        }
        self
    }

    fn encoded(
        &self,
        encoder: &mut CellEncoder,
        options: &CellOptions,
        hold: Option<&mut ColorHold>,
    ) -> CellFrame {
        let view = DrawnView {
            colors: &self.colors,
            tags: &self.tags,
            cells: self.cells,
            samples: self.samples,
        };
        let mut out = CellFrame::default();
        encoder
            .encode(&view, options, hold, &mut out)
            .expect("fits");
        out
    }
}

/// `GpuCells` with a stream, fed with pictures.
struct Gpu {
    context: GpuContext,
    cells: GpuCells,
    stream: CellStream,
}

impl Gpu {
    fn new(context: &GpuContext) -> Self {
        Self {
            context: context.clone(),
            cells: GpuCells::new(context).expect("supported"),
            stream: CellStream::new(context),
        }
    }

    fn upload(
        &self,
        words: &[u32],
        size: [usize; 2],
        format: wgpu::TextureFormat,
    ) -> wgpu::Texture {
        let [width, height] = size.map(|side| u32::try_from(side).expect("small"));
        self.context.device().create_texture_with_data(
            self.context.queue(),
            &wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::util::TextureDataOrder::LayerMajor,
            bytemuck::cast_slice(words),
        )
    }

    fn submit(&mut self, picture: &Picture, options: &CellOptions) -> CellTicket {
        let size = picture.size();
        let colors = self.upload(&picture.colors, size, wgpu::TextureFormat::Rgba8Unorm);
        let tags = self.upload(&picture.tags, size, wgpu::TextureFormat::R32Uint);
        let [colors, tags] = [colors, tags].map(|texture| texture.create_view(&Default::default()));
        let drawn = DrawnSamples {
            colors: &colors,
            tags: &tags,
            cells: picture.cells,
            samples: picture.samples,
        };
        let mut encoder = self
            .context
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let ticket = self
            .cells
            .encode(&mut encoder, &mut self.stream, &drawn, options, false)
            .expect("supported");
        let submission = self.context.queue().submit([encoder.finish()]);
        self.stream.submitted(ticket, &submission);
        ticket
    }

    fn collect(&mut self, ticket: CellTicket) -> Arc<CellFrame> {
        self.stream.collect(ticket, LONG).expect("read")
    }

    fn encoded(&mut self, picture: &Picture, options: &CellOptions) -> Arc<CellFrame> {
        let ticket = self.submit(picture, options);
        self.collect(ticket)
    }
}

#[track_caller]
fn assert_same(gpu: &CellFrame, cpu: &CellFrame, what: &str) {
    assert_eq!(
        (gpu.size(), gpu.encoding()),
        (cpu.size(), cpu.encoding()),
        "{what}"
    );
    let wrong = gpu.cells().iter().zip(cpu.cells());
    let wrong: Vec<_> = wrong.enumerate().filter(|(_, (a, b))| a != b).collect();
    assert!(
        wrong.is_empty(),
        "{what}: {} of {} wrong, first (index, (GPU, CPU)) {:?}",
        wrong.len(),
        cpu.cells().len(),
        wrong[0]
    );
}

/// Every palette with every dither the GPU does.
fn paints(random: &mut Seeded) -> Vec<CellOptions> {
    let ansi: [Rgb; 16] = std::array::from_fn(|_| random.color());
    let mut all = Vec::new();
    for (palette, dither, ansi) in [
        (Palette::TrueColor, Dither::None, None),
        (Palette::TrueColor, Dither::Ordered, None),
        (Palette::TrueColor, Dither::ErrorDiffusion, None),
        (Palette::Xterm256 { dither: false }, Dither::None, None),
        (Palette::Xterm256 { dither: false }, Dither::Ordered, None),
        (Palette::Xterm256 { dither: true }, Dither::None, None),
        (Palette::Ansi16, Dither::None, None),
        (Palette::Ansi16, Dither::Ordered, None),
        (Palette::Ansi16, Dither::None, Some(ansi)),
        (Palette::Ansi16, Dither::Ordered, Some(ansi)),
    ] {
        for quantize in [0, 7, 255] {
            all.push(
                CellOptions::new()
                    .paint(PaintOptions { palette, quantize })
                    .dither(dither)
                    .ansi(ansi),
            );
        }
    }
    all
}

#[test]
fn cells_are_the_cpus_bit_for_bit() {
    let Some(context) = context() else { return };
    let mut gpu = Gpu::new(&context);
    let mut encoder = CellEncoder::new();
    let mut random = Seeded(1);
    let paints = paints(&mut random);
    for encoding in CellEncoding::ALL {
        for samples in [[1, 1], [2, 1], [1, 2], [2, 2], [2, 4], [4, 4]] {
            let picture = Picture::new(Size::new(61, 23), encoding, samples).random(&mut random);
            for options in &paints {
                let options = options.encoding(encoding);
                assert_same(
                    &gpu.encoded(&picture, &options),
                    &picture.encoded(&mut encoder, &options, None),
                    &format!("{samples:?} {options:?}"),
                );
            }
        }
    }
}

/// Every colour there is, or nearly, through every palette.
#[test]
fn palettes_are_the_cpus_for_every_level() {
    let Some(context) = context() else { return };
    let mut gpu = Gpu::new(&context);
    let mut encoder = CellEncoder::new();
    let mut random = Seeded(2);
    let paints = paints(&mut random);
    // 33 levels of each channel and all greys, one to a cell's half.
    let level = |step: u32| (step * 8).min(255);
    let mut colors: Vec<u32> = (0..33 * 33 * 33)
        .map(|index| {
            let (red, green, blue) = (index % 33, index / 33 % 33, index / 1089);
            level(red) | level(green) << 8 | level(blue) << 16
        })
        .chain((0..256).map(|grey| grey * 0x01_0101))
        .map(opaque)
        .collect();
    let mut picture = Picture::new(Size::new(190, 96), CellEncoding::HalfBlocks, [1, 1]);
    colors.resize(picture.colors.len(), opaque(0));
    picture.colors = colors;
    for options in &paints {
        assert_same(
            &gpu.encoded(&picture, options),
            &picture.encoded(&mut encoder, options, None),
            &format!("{options:?}"),
        );
    }
}

/// Frames that change here and there, all over, in size and in kind: put together from changes
/// they are those read whole, which are the CPU's.
#[test]
fn changes_come_to_the_whole_frame() {
    let Some(context) = context() else { return };
    let [mut whole, mut changes] = [Gpu::new(&context), Gpu::new(&context)];
    let mut encoder = CellEncoder::new();
    let mut random = Seeded(3);
    let sizes = [Size::new(80, 24), Size::new(24, 80), Size::new(200, 60)];
    for step in 0..12 {
        let encoding = CellEncoding::ALL[step % 5];
        let palette = [
            Palette::TrueColor,
            Palette::Xterm256 { dither: true },
            Palette::Ansi16,
        ][step / 2 % 3];
        let options = CellOptions::new()
            .encoding(encoding)
            .paint(PaintOptions {
                palette,
                quantize: 0,
            })
            .hold([0, 0, 9][step % 3]);
        let mut hold = ColorHold::new(9);
        let mut picture = Picture::new(sizes[step / 3 % 3], encoding, [1, 1]).random(&mut random);
        let count = u32::from(picture.cells.width) * u32::from(picture.cells.height);
        // A still, a little, more than there is room for, nearly all, a little, a still.
        for changed in [0, 0, 5, 5, count / 2, count * 9 / 10, 9, 0, 1] {
            for _ in 0..changed {
                picture.fill(random.below(count) as usize, &mut random);
            }
            let holding = (options.hold > 0).then_some(&mut hold);
            let cpu = picture.encoded(&mut encoder, &options, holding);
            let what = format!("step {step}, {changed} changed");
            assert_same(&whole.encoded(&picture, &options), &cpu, &what);
            let options = options.diff_readback(true);
            assert_same(&changes.encoded(&picture, &options), &cpu, &what);
        }
    }
    let [whole, changes] = [&whole, &changes].map(|gpu| gpu.stream.bytes_read());
    assert!(changes * 10 < whole * 7, "{changes} of {whole} bytes");
}

/// Frames on their way together, collected in any order or not at all.
#[test]
fn frames_in_flight_keep_apart() {
    let Some(context) = context() else { return };
    let mut gpu = Gpu::new(&context);
    let mut encoder = CellEncoder::new();
    let mut random = Seeded(4);
    let options = CellOptions::new()
        .encoding(CellEncoding::Sextants)
        .diff_readback(true);
    let mut picture =
        Picture::new(Size::new(50, 20), CellEncoding::Sextants, [1, 1]).random(&mut random);
    let mut flying = Vec::new();
    for step in 0..400 {
        for _ in 0..random.below(30) {
            picture.fill(random.below(1000) as usize, &mut random);
        }
        let cpu = picture.encoded(&mut encoder, &options, None);
        flying.push((gpu.submit(&picture, &options), cpu));
        // For a while nothing is collected.
        while !flying.is_empty() && (flying.len() > 6 || random.one_in(2)) {
            let at = random.below(u32::try_from(flying.len()).expect("few")) as usize;
            let (ticket, cpu) = flying.remove(at);
            if random.one_in(3) || (200..260).contains(&step) {
                gpu.stream.give_up(ticket);
                assert!(gpu.stream.collect(ticket, LONG).is_err());
            } else {
                assert_same(&gpu.collect(ticket), &cpu, &format!("step {step}"));
            }
        }
        if step == 300 {
            gpu.stream.forget();
            for (ticket, cpu) in flying.drain(..) {
                // Those read on the way to a later one are still there.
                if let Ok(cells) = gpu.stream.collect(ticket, LONG) {
                    assert_same(&cells, &cpu, "read before");
                }
            }
        }
    }
    for (ticket, cpu) in flying {
        assert_same(&gpu.collect(ticket), &cpu, "the last");
    }
}

fn scene(seed: u64, cells: Size, density: [u16; 2]) -> Arc<SceneList> {
    let mut recorder = Recorder::new();
    support::scene(seed, cells, density).record(&mut recorder);
    recorder.finish()
}

/// The CPU's cells of the samples in `frame`.
fn cells_of(
    frame: &FrameBuffer,
    cells: Size,
    options: &CellOptions,
    samples: [u16; 2],
) -> CellFrame {
    let mut frame = frame.clone();
    let (colors, _, tags) = frame.buffers_mut(frame.pixels());
    let view = DrawnView {
        colors,
        tags,
        cells,
        samples,
    };
    let mut out = CellFrame::default();
    CellEncoder::new()
        .encode(&view, options, None, &mut out)
        .expect("fits");
    out
}

/// A backend's cells, tags and image are those of the frame drawn with them, however late they
/// are collected.
#[test]
fn a_backends_cells_belong_to_their_frame() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context).expect("supported");
    for encoding in CellEncoding::ALL {
        for samples in [[1, 1], [2, 2], [2, 4]] {
            let options = CellOptions::new().encoding(encoding).diff_readback(true);
            let spec = RenderSpec::new()
                .frame()
                .cells(options)
                .image(ImagePixelFormat::Rgba8)
                .samples(samples);
            let mut flying = Vec::new();
            for seed in 0..6 {
                let cells = Size::new(if seed < 3 { 40 } else { 33 }, 12);
                // Each scene twice: at first much changes, then nothing.
                let scene = scene(seed / 2, cells, encoding.density());
                flying.push((gpu.submit(&scene, &spec).expect("drawn"), cells));
                if flying.len() == 3 {
                    collect(&mut gpu, flying.remove(0), &options, samples);
                }
            }
            for frame in flying {
                collect(&mut gpu, frame, &options, samples);
            }
        }
    }
}

fn collect(
    gpu: &mut GpuBackend,
    (ticket, cells): (bmux_tui_components::raster3d::Ticket, Size),
    options: &CellOptions,
    samples: [u16; 2],
) {
    let rendered = gpu
        .collect(ticket, Wait::Block)
        .expect("drawn")
        .expect("waited");
    let frame = rendered.frame().expect("asked for");
    let expected = cells_of(frame, cells, options, samples);
    assert_same(
        rendered.cells().expect("asked for"),
        &expected,
        &format!("{samples:?} {options:?}"),
    );
    let Some(ImagePayload::Pixels { bytes, width, .. }) = rendered.image() else {
        panic!("an image was asked for");
    };
    let [across, down] = samples.map(u32::from);
    let shift = (across * down).trailing_zeros();
    for (number, pixel) in (0..).zip(bytes.as_chunks::<4>().0) {
        let (x, y) = (number % width * across, number / width * down);
        let mut sums = [across * down / 2; 3];
        for (dx, dy) in (0..down).flat_map(|dy| (0..across).map(move |dx| (dx, dy))) {
            let side = |side| u16::try_from(side).expect("small");
            let color = frame.pixel(side(x + dx), side(y + dy)).expect("a sample");
            for (sum, channel) in sums.iter_mut().zip([color.r, color.g, color.b]) {
                *sum += u32::from(channel);
            }
        }
        let mean = sums.map(|sum| sum >> shift);
        assert_eq!([0, 1, 2].map(|k| u32::from(pixel[k])), mean, "{x}, {y}");
    }
}

#[test]
fn what_only_the_cpu_does_is_refused() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let palette = |palette| PaintOptions {
        palette,
        quantize: 0,
    };
    let diffused = CellOptions::new()
        .paint(palette(Palette::Ansi16))
        .dither(Dither::ErrorDiffusion);
    let half_blocks = scene(1, Size::new(20, 8), [1, 2]);
    for (spec, why) in [
        (RenderSpec::new().cells(diffused), "error diffusion"),
        (RenderSpec::new().frame().samples([3, 1]), "3 x 1 samples"),
        (
            RenderSpec::new().cells(CellOptions::new().encoding(CellEncoding::Octants)),
            "octants cells need",
        ),
    ] {
        let error = gpu.submit(&half_blocks, &spec).expect_err("refused");
        let RenderError::Unsupported(text) = &error else {
            panic!("{error}");
        };
        assert!(text.contains(why), "{text}");
    }
    // With every colour there is no error to diffuse.
    let plain = CellOptions::new().dither(Dither::ErrorDiffusion);
    let spec = RenderSpec::new().cells(plain);
    assert!(gpu.render(&half_blocks, &spec).is_ok());
}
