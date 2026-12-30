//! How long looks take on this machine's GPU: with still text, while typing and while
//! everything scrolls.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_gpu::GpuContext;
use bmux_render_shaders::{
    AnimationMode, FrameUniforms, ParameterValues, ShaderPackage, ThemeUniforms,
};

use crate::{Chain, Effect, EffectKey, Frame, Graph, Program, Rect, Region, Target};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;
/// Frames drawn before any is measured, so that afterglow has ended and clocks are up.
const WARM: u32 = 60;
/// How long to wait for the passes with the look's values built in.
const LONGEST_BUILD: Duration = Duration::from_secs(10);
/// A key is pressed every so many frames.
const KEY: u32 = 4;

/// What happens on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// Nothing: only the look itself moves.
    Still,
    /// A character appears every fourth frame.
    Typing,
    /// Every pixel changes in every frame.
    Scrolling,
}

impl Activity {
    pub const ALL: [Self; 3] = [Self::Still, Self::Typing, Self::Scrolling];

    const fn frames(self) -> u32 {
        match self {
            Self::Still => 120,
            Self::Typing => 80,
            Self::Scrolling => 60,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Still => "still",
            Self::Typing => "typing",
            Self::Scrolling => "scrolling",
        }
    }
}

/// Milliseconds of the frames of one activity.
#[derive(Debug, Clone, PartialEq)]
pub struct Times {
    pub activity: Activity,
    /// Of the passes, by the GPU's own clock; `None` where it has none.
    pub gpu: Option<Spread>,
    /// From handing a frame to the GPU until it is done.
    pub whole: Spread,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spread {
    pub median: f32,
    /// 19 of 20 frames take no longer.
    pub p95: f32,
    pub most: f32,
}

impl Spread {
    fn of(mut all: Vec<f32>) -> Self {
        all.sort_by(f32::total_cmp);
        let at = |part: usize| all.get((all.len() * part / 100).min(all.len().saturating_sub(1)));
        let read = |part| at(part).copied().unwrap_or_default();
        Self {
            median: read(50),
            p95: read(95),
            most: read(100),
        }
    }
}

/// What one look costs at one size.
#[derive(Debug, Clone, PartialEq)]
pub struct Measured {
    pub size: [u32; 2],
    pub times: Vec<Times>,
    /// Average GPU milliseconds of each pass, over the runs that drew all or a part of it.
    pub passes: Vec<(String, f32)>,
    /// GPU memory of the look's textures.
    pub bytes: u64,
}

/// Measures `package` with `values` over text of `size` pixels. It takes about 320 frames, one
/// after the other, and should have the GPU to itself. `lighter` is as in [`Effect`].
///
/// # Errors
///
/// * What the device refused.
pub fn measure(
    context: &GpuContext,
    package: &Arc<ShaderPackage>,
    values: &ParameterValues,
    lighter: bool,
    size: [u32; 2],
    mode: AnimationMode,
) -> Result<Measured, String> {
    let program = Arc::new(Program::build(context, package, FORMAT, None)?);
    let mut bench = Bench::new(context, size, &program, values);
    bench.lighter = lighter;
    bench.moves = mode != AnimationMode::Static;
    let started = Instant::now();
    let mut frame = 0;
    while frame < WARM || (!bench.graph.is_tuned(KEY_OF_IT) && started.elapsed() < LONGEST_BUILD) {
        bench.frame(&Region::default())?;
        frame += 1;
    }
    let mut times = Vec::new();
    for activity in Activity::ALL {
        bench.moves = match activity {
            Activity::Still => mode == AnimationMode::Animated,
            _ => mode != AnimationMode::Static,
        };
        let (mut gpu, mut whole) = (Vec::new(), Vec::new());
        for at in 0..activity.frames() {
            let damage = bench.change(activity, at);
            let (ms, passes) = bench.frame(&damage)?;
            whole.push(ms);
            gpu.extend(passes);
        }
        times.push(Times {
            activity,
            gpu: (!gpu.is_empty()).then(|| Spread::of(gpu)),
            whole: Spread::of(whole),
        });
    }
    let cost = bench.graph.cost(KEY_OF_IT).unwrap_or_default();
    let passes = package
        .manifest
        .passes
        .iter()
        .zip(cost)
        .filter(|(_, ms)| **ms > 0.0)
        .map(|(pass, ms)| (pass.name.clone(), *ms))
        .collect();
    Ok(Measured {
        size,
        times,
        passes,
        bytes: bench.graph.bytes(),
    })
}

const KEY_OF_IT: EffectKey = EffectKey {
    pane: None,
    effect: 1,
};

struct Bench<'a> {
    context: &'a GpuContext,
    graph: Graph,
    program: &'a Arc<Program>,
    values: &'a ParameterValues,
    moves: bool,
    lighter: bool,
    /// Two screens of text, one above the other, that scrolling moves through.
    text: wgpu::Texture,
    screen: wgpu::Texture,
    uniforms: FrameUniforms,
    /// Of a character.
    cell: [u32; 2],
    line: u32,
    typed: u32,
}

fn texture(context: &GpuContext, [width, height]: [u32; 2]) -> wgpu::Texture {
    context.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("measured picture"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[FORMAT.remove_srgb_suffix()],
    })
}

/// Something like text: strokes in several colours, lines of different lengths.
fn text([width, height]: [u32; 2], cell: [u32; 2]) -> Vec<u8> {
    const COLORS: [[u8; 4]; 4] = [
        [230, 230, 230, 255],
        [123, 192, 229, 255],
        [121, 195, 152, 255],
        [239, 175, 97, 255],
    ];
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            let (column, row) = (x / cell[0], y / cell[1]);
            let (dx, dy) = (x % cell[0] * 8 / cell[0], y % cell[1] * 16 / cell[1]);
            let glyph = (column * 31 + row * 17) % 13;
            let stroke = (3..13).contains(&dy)
                && (1..7).contains(&dx)
                && (dx == 1 + glyph % 5 || dy == 3 + glyph % 9 || dy == 12 - glyph % 4);
            let line = glyph != 0 && column < 20 + row * 37 % 90;
            pixels.extend(if stroke && line {
                COLORS[(column / 9 + row) as usize % COLORS.len()]
            } else {
                [30, 26, 26, 255]
            });
        }
    }
    pixels
}

impl<'a> Bench<'a> {
    #[allow(clippy::cast_precision_loss)] // Sizes of a window.
    fn new(
        context: &'a GpuContext,
        size: [u32; 2],
        program: &'a Arc<Program>,
        values: &'a ParameterValues,
    ) -> Self {
        let scale = (size[1] / 1080).max(1);
        let cell = [9 * scale, 18 * scale];
        let twice = [size[0], size[1] * 2];
        let all = texture(context, twice);
        context.queue().write_texture(
            all.as_image_copy(),
            &text(twice, cell),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size[0] * 4),
                rows_per_image: None,
            },
            all.size(),
        );
        let bench = Self {
            context,
            graph: Graph::new(context),
            program,
            values,
            moves: true,
            lighter: false,
            text: all,
            screen: texture(context, size),
            uniforms: FrameUniforms {
                time_delta: 1.0 / 60.0,
                frame_rate: 60.0,
                scale_factor: scale as f32,
                cell_size: cell.map(|side| side as f32),
                grid_size: [size[0] / cell[0], size[1] / cell[1]].map(|count| count as f32),
                ..FrameUniforms::default()
            },
            cell,
            line: 0,
            typed: 0,
        };
        bench.copy(0, Rect::of_size(size));
        bench
    }

    /// Shows the text from `line` on in `rect`.
    fn copy(&self, line: u32, rect: Rect) {
        let mut encoder = self
            .context
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let at = |y| wgpu::Origin3d { x: rect.x, y, z: 0 };
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                origin: at(rect.y + line),
                ..self.text.as_image_copy()
            },
            wgpu::TexelCopyTextureInfo {
                origin: at(rect.y),
                ..self.screen.as_image_copy()
            },
            wgpu::Extent3d {
                width: rect.width,
                height: rect.height,
                depth_or_array_layers: 1,
            },
        );
        self.context.queue().submit([encoder.finish()]);
    }

    /// Changes the screen as frame `at` of `activity` does.
    fn change(&mut self, activity: Activity, at: u32) -> Region {
        let size = [self.screen.width(), self.screen.height()];
        let [width, height] = self.cell;
        let rect = match activity {
            Activity::Still => return Region::default(),
            Activity::Typing if !at.is_multiple_of(KEY) => return Region::default(),
            Activity::Typing => {
                self.typed += 1;
                Rect::new(
                    self.typed * width % (size[0] - width),
                    size[1] / 2 / height * height,
                    width,
                    height,
                )
            }
            Activity::Scrolling => {
                self.line = (self.line + height) % size[1];
                Rect::of_size(size)
            }
        };
        // A typed character is the one a line further down.
        let from = match activity {
            Activity::Typing => self.line + height,
            _ => self.line,
        };
        self.copy(from, rect);
        Region::from(rect)
    }

    /// Draws a frame and waits for it. Returns its milliseconds and those its passes took.
    fn frame(&mut self, damage: &Region) -> Result<(f32, Option<f32>), String> {
        let device = self.context.device();
        let done = || {
            device
                .poll(wgpu::PollType::wait_indefinitely())
                .map_err(|error| error.to_string())
        };
        done()?;
        self.uniforms.animating = i32::from(self.moves);
        let area = Rect::of_size([self.screen.width(), self.screen.height()]);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        self.graph.encode(
            &mut encoder,
            &Frame {
                composition: &self.screen,
                layers: &[],
                theme: &ThemeUniforms::default(),
                chains: &[Chain {
                    target: Target {
                        pane: None,
                        area,
                        visible: vec![area],
                    },
                    effects: vec![Effect {
                        id: KEY_OF_IT.effect,
                        program: self.program,
                        values: self.values,
                        uniforms: &self.uniforms,
                        lighter: self.lighter,
                    }],
                }],
                damage,
            },
        );
        let commands = encoder.finish();
        let started = Instant::now();
        let submission = self.context.queue().submit([commands]);
        done()?;
        let whole = started.elapsed();
        self.graph.submitted(&submission);
        if self.context.is_lost() {
            return Err("the GPU was lost".into());
        }
        let passes = self.graph.wait_for_times(Duration::from_secs(5));
        if self.moves {
            self.uniforms.time += self.uniforms.time_delta;
            self.uniforms.frame += 1;
        }
        Ok((whole.as_secs_f32() * 1.0e3, passes))
    }
}

/// `measured` as lines of a table, under [`HEADER`].
#[must_use]
pub fn table(look: &str, measured: &Measured) -> String {
    let mut out = String::new();
    for times in &measured.times {
        let shown = times.gpu.unwrap_or(times.whole);
        let _ = writeln!(
            out,
            "{look:<11} {:>9}  {:<9} {:>7.2} {:>7.2} {:>7.2}  {:>7.2}  {:>6}",
            format!("{}x{}", measured.size[0], measured.size[1]),
            times.activity.name(),
            shown.median,
            shown.p95,
            shown.most,
            times.whole.median,
            measured.bytes >> 20,
        );
    }
    out
}

/// GPU milliseconds of a frame's passes, then of the whole frame until it is done.
pub const HEADER: &str =
    "look             size  text       median     p95    most    whole     MiB";
