//! One backend that is the GPU's or the CPU's, whichever is there, right and faster.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, channel};
use std::time::{Duration, Instant};

use bmux_cpu_dispatch::Limit;
use bmux_gpu::{ContextOptions, GpuContext, RetryPolicy, SharedGpu, Unavailable};
use bmux_render_policy::{AdapterKind, AdapterRequest, Backend, Consumer, Settings, gpu_request};
use bmux_tui_components::raster3d::{
    BackendInfo, CellEncoding, CellOptions, CpuBackend, Dither, RenderBackend, RenderError,
    RenderSpec, Rendered, SceneList, Ticket, Wait,
};

use crate::backend::{GpuBackend, undrawable};
use crate::cells::{dither, palette};
use crate::check::{check, check_scene};

/// Uncollected frames kept before the oldest is dropped.
const MAX_WAITING: usize = 8;

/// How long a GPU may take for a frame before the CPU draws it: an adapter that takes this long
/// is hung.
const PATIENCE: Duration = Duration::from_secs(2);

/// Frames drawn to compare the two, after one of each that is not counted.
const TRIALS: usize = 5;

/// How long both rest before each: a GPU that rests between frames slows its clock, so one kept
/// busy looks faster than it is for a view drawn 30 times a second. Turn about, each rests twice
/// as long.
const REST: Duration = Duration::from_millis(16);

/// The GPU has to take less than this share of the CPU's time: it is not worth a tie.
const WORTH: f64 = 0.9;

/// How a kind of frame is drawn, and why.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Choice {
    /// Whether the GPU draws it.
    pub gpu: bool,
    /// Pixels of the frame it was decided for, or samples where a pixel has several.
    pub pixels: u64,
    /// Why.
    pub why: String,
    /// How long the CPU and the GPU (with its readback) took for it, where both were tried.
    pub times: Option<[Duration; 2]>,
}

/// What an [`AutoBackend`] draws with, and why.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Report {
    /// The GPU in use or at hand, if any.
    pub adapter: Option<String>,
    /// Why there is a GPU, or none.
    pub why: String,
    /// The choice for each stream of frames drawn so far.
    pub streams: BTreeMap<u32, Choice>,
}

impl fmt::Display for Report {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.adapter {
            Some(adapter) => write!(formatter, "GPU: {adapter} ({})", self.why)?,
            None => write!(formatter, "GPU: none ({})", self.why)?,
        }
        for (stream, choice) in &self.streams {
            let with = if choice.gpu { "GPU" } else { "CPU" };
            write!(formatter, "; view {stream}: {with}, {}", choice.why)?;
        }
        Ok(())
    }
}

/// What a worker thread comes back with.
#[derive(Debug)]
enum News {
    /// A backend ready to draw, or why there is none.
    Prepared(Result<Box<GpuBackend>, Unavailable>),
    /// The backend back from a trial, unless it failed, with its and the CPU's times.
    Tried {
        gpu: Option<Box<GpuBackend>>,
        kind: Kind,
        outcome: Result<[Duration; 2], RenderError>,
    },
    /// The backend back from a first frame of a scene, unless it failed.
    Learned(Result<Box<GpuBackend>, String>),
}

/// What a worker is to do with the GPU's backend.
#[derive(Debug)]
struct Task {
    kind: Kind,
    scene: Arc<SceneList>,
    spec: RenderSpec,
    /// Whether to time both, or only to draw what the GPU will draw from then on.
    compare: bool,
}

/// Where the GPU's backend is.
#[derive(Debug)]
enum Gpu {
    /// There is none, and will not be.
    Never,
    /// There may be one from then on.
    After(Instant),
    /// A worker has it, or makes it.
    Away(Receiver<News>),
    Here(Box<GpuBackend>),
}

/// Frames that cost about the same to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Kind {
    stream: u32,
    /// The power of two its pixels are nearest to: twice or half as many is another kind.
    size: u32,
    pixels: u64,
    lit: bool,
    frame: bool,
    image: bool,
    /// The encoding, the palette and the dither, which cost what they cost on either.
    cells: Option<(CellEncoding, u32, Dither)>,
    samples: [u16; 2],
}

impl Kind {
    fn of(scene: &SceneList, spec: &RenderSpec) -> Self {
        let size = scene.pixels();
        let [across, down] = spec.samples.map(u64::from);
        let pixels = u64::from(size.width) * u64::from(size.height) * across * down;
        Self {
            stream: spec.stream,
            size: (pixels * pixels / 2).max(1).ilog2() / 2,
            pixels,
            lit: !scene.lights().is_empty(),
            frame: spec.frame,
            image: spec.image.is_some(),
            cells: spec.cells.map(|options| {
                let palette = palette(options.paint.palette);
                (options.encoding, palette, dither(&options))
            }),
            samples: spec.samples,
        }
    }

    fn like(self, other: Self) -> bool {
        self == Self {
            pixels: self.pixels,
            ..other
        }
    }
}

/// A frame on its way, with what it takes to draw it again.
#[derive(Debug)]
struct Waiting {
    ticket: Ticket,
    scene: Arc<SceneList>,
    spec: RenderSpec,
    /// Which of the GPU backends there have been draws it; none for the CPU's.
    gpu: Option<u64>,
    /// Its ticket at the backend that draws it.
    inner: Ticket,
}

/// Draws scenes on the GPU where that is allowed, right and faster, and on the CPU otherwise.
///
/// The CPU draws at once. Meanwhile a thread of its own looks for a GPU as the settings say,
/// checks that it draws what the CPU draws, and gives it over: a driver that is slow to start,
/// or hangs, never holds up a frame. With `backend = "auto"` each kind of view is then drawn by
/// both, again off to the side, and the faster one keeps it; with `"gpu"` the GPU gets
/// whatever it can draw. Software adapters are used only when asked for by name or by
/// `"gpu"`, since a CPU renderer beats a driver that itself runs on the CPU.
///
/// A frame whose device is lost, or that fails, is drawn again on the CPU, so callers see no
/// error; the GPU is tried again later, after longer and longer waits.
#[derive(Debug)]
pub struct AutoBackend {
    shared: &'static SharedGpu,
    request: Option<AdapterRequest>,
    /// Whether the GPU draws what it can, faster or not.
    forced: bool,
    threads: Option<NonZeroUsize>,
    simd: Option<Limit>,
    retry: RetryPolicy,
    cpu: CpuBackend,
    gpu: Gpu,
    /// Failures of a device that was not lost by them, which [`SharedGpu`] does not count.
    failures: u32,
    failed_at: Option<Instant>,
    /// How many GPU backends there have been: their tickets are not each other's.
    made: u64,
    /// What to do once the GPU has delivered what it owes.
    wanted: Option<Task>,
    adapter: Option<String>,
    why: String,
    /// The kinds of frames decided, the latest last.
    decided: Vec<(Kind, Choice)>,
    waiting: VecDeque<Waiting>,
    submitted: u64,
}

impl AutoBackend {
    /// A backend as `settings` (those of [`Consumer::Raster3d`]) say, on the process's GPU.
    #[must_use]
    pub fn new(settings: &Settings) -> Self {
        Self::on(SharedGpu::process(), settings, RetryPolicy::default())
    }

    /// A backend as `settings` say, on `shared`'s GPU, which waits by `retry` after a failure
    /// that did not lose the device.
    #[must_use]
    pub fn on(shared: &'static SharedGpu, settings: &Settings, retry: RetryPolicy) -> Self {
        let request = gpu_request(Consumer::Raster3d, settings);
        let threads = NonZeroUsize::new(settings.cpu_threads.value);
        let simd = settings.simd.is_set().then_some(settings.simd.value);
        let mut backend = Self {
            shared,
            forced: settings.backend.value == Backend::Gpu,
            threads,
            simd,
            retry,
            cpu: cpu(threads, simd),
            gpu: Gpu::Never,
            failures: 0,
            failed_at: None,
            made: 0,
            wanted: None,
            adapter: None,
            why: "not looked for yet".to_owned(),
            decided: Vec::new(),
            waiting: VecDeque::new(),
            submitted: 0,
            request,
        };
        if backend.request.is_some() {
            backend.prepare();
        } else {
            "backend = \"cpu\"".clone_into(&mut backend.why);
        }
        backend
    }

    /// What it draws with now, and why.
    #[must_use]
    pub fn report(&self) -> Report {
        let mut streams = BTreeMap::new();
        for (kind, choice) in &self.decided {
            streams.insert(kind.stream, choice.clone());
        }
        Report {
            adapter: self.adapter.clone(),
            why: self.why.clone(),
            streams,
        }
    }

    /// Wait up to `timeout` for what is going on to the side (a GPU being prepared, or a
    /// comparison) to end; whether nothing is going on any more. For tools and tests: drawing
    /// never needs it.
    pub fn settle(&mut self, timeout: Duration) -> bool {
        let Gpu::Away(news) = &self.gpu else {
            return true;
        };
        match news.recv_timeout(timeout) {
            Ok(news) => self.hear(news),
            Err(RecvTimeoutError::Timeout) => return false,
            Err(RecvTimeoutError::Disconnected) => self.worker_died(),
        }
        true
    }

    /// Make a backend on a thread of its own.
    fn prepare(&mut self) {
        let Some(request) = self.request.clone() else {
            return;
        };
        let (shared, again) = (self.shared, self.failures > 0);
        self.work(move || News::Prepared(prepared(shared, &request, again)));
    }

    fn work(&mut self, work: impl FnOnce() -> News + Send + 'static) {
        let (send, news) = channel();
        let spawned = std::thread::Builder::new()
            .name("raster3d-gpu".to_owned())
            // Whoever waited for the news may be gone.
            .spawn(move || drop(send.send(work())));
        self.gpu = match spawned {
            Ok(_) => Gpu::Away(news),
            Err(error) => {
                self.why = format!("no thread for it: {error}");
                Gpu::Never
            }
        };
    }

    fn worker_died(&mut self) {
        self.failed("its thread ended early");
    }

    fn hear(&mut self, news: News) {
        match news {
            News::Prepared(Ok(mut gpu)) => {
                let context = gpu.renderer().context();
                self.adapter = Some(context.info().to_string());
                context.reason().clone_into(&mut self.why);
                switchy_log::info!("raster3d can draw on {}", context.info());
                self.made += 1;
                self.gpu = Gpu::Here(gpu);
            }
            News::Prepared(Err(unavailable)) => {
                self.adapter = None;
                self.why = unavailable.to_string();
                self.gpu = match unavailable {
                    Unavailable::RetryIn(_, wait) => Gpu::After(Instant::now() + wait),
                    Unavailable::GivenUp(_) | Unavailable::CheckFailed(_) => Gpu::Never,
                };
            }
            News::Tried { gpu, kind, outcome } => match (gpu, outcome) {
                (Some(gpu), Ok(times)) => {
                    self.gpu = Gpu::Here(gpu);
                    self.decide(kind, faster(kind.pixels, times));
                }
                (Some(gpu), Err(error)) => {
                    // It works, but not for this.
                    self.gpu = Gpu::Here(gpu);
                    let choice = Choice {
                        gpu: false,
                        pixels: kind.pixels,
                        why: error.to_string(),
                        times: None,
                    };
                    self.decide(kind, choice);
                }
                (None, outcome) => {
                    let why = outcome.err().map(|error| error.to_string());
                    self.failed(&why.unwrap_or_default());
                }
            },
            News::Learned(Ok(gpu)) => self.gpu = Gpu::Here(gpu),
            News::Learned(Err(why)) => self.failed(&why),
        }
    }

    fn decide(&mut self, kind: Kind, choice: Choice) {
        self.decided.retain(|(decided, _)| !decided.like(kind));
        // Views that keep changing size or streams do not pile up.
        if self.decided.len() >= 32 {
            self.decided.remove(0);
        }
        self.decided.push((kind, choice));
    }

    /// Give the GPU up for now.
    fn failed(&mut self, why: &str) {
        switchy_log::warn!("raster3d draws on the CPU: {why}");
        self.adapter = None;
        let now = Instant::now();
        if self
            .failed_at
            .is_some_and(|at| now.duration_since(at) >= self.retry.stable)
        {
            self.failures = 0;
        }
        self.failed_at = Some(now);
        self.failures += 1;
        (self.gpu, self.why) = self.retry.wait_after(self.failures).map_or_else(
            || (Gpu::Never, format!("{why}; not trying again")),
            |wait| {
                let again = format!("{why}; trying again in {} s", wait.as_secs());
                (Gpu::After(now + wait), again)
            },
        );
    }

    /// See what the worker has done, and start it again when it is time.
    fn look(&mut self) {
        match &self.gpu {
            Gpu::Away(news) => match news.try_recv() {
                Ok(news) => self.hear(news),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.worker_died(),
            },
            Gpu::After(then) if Instant::now() >= *then => self.prepare(),
            Gpu::After(_) | Gpu::Never | Gpu::Here(_) => {}
        }
        self.start();
    }

    /// Start what is wanted, if anything. It takes the GPU's backend away, so not
    /// while that owes frames: until those are collected or given up, it gets no more.
    fn start(&mut self) {
        if !matches!(&self.gpu, Gpu::Here(gpu) if gpu.waiting() == 0) {
            return;
        }
        let Some(task) = self.wanted.take() else {
            return;
        };
        let Task {
            kind, scene, spec, ..
        } = task;
        let Gpu::Here(mut gpu) = std::mem::replace(&mut self.gpu, Gpu::Never) else {
            return;
        };
        if !task.compare {
            self.work(move || {
                News::Learned(match gpu.render(&scene, &spec) {
                    Ok(_) | Err(RenderError::Unsupported(_)) => Ok(gpu),
                    Err(error) => Err(error.to_string()),
                })
            });
            return;
        }
        let mut cpu = cpu(self.threads, self.simd);
        self.work(move || {
            let outcome = tried(&mut gpu, &mut cpu, &scene, &spec);
            let works = matches!(&outcome, Ok(_) | Err(RenderError::Unsupported(_)));
            News::Tried {
                gpu: works.then_some(gpu),
                kind,
                outcome,
            }
        });
    }

    /// Have a worker do what `scene` needs, the CPU drawing meanwhile.
    fn want(&mut self, kind: Kind, scene: &Arc<SceneList>, spec: &RenderSpec, compare: bool) {
        self.wanted.get_or_insert_with(|| Task {
            kind,
            scene: Arc::clone(scene),
            spec: *spec,
            compare,
        });
        self.start();
    }

    /// Whether the GPU draws `scene` now. What takes long, as compiling its effects or a
    /// comparison, is started where nobody waits for it.
    fn on_gpu(&mut self, scene: &Arc<SceneList>, spec: &RenderSpec) -> bool {
        let Gpu::Here(gpu) = &self.gpu else {
            return false;
        };
        let kind = Kind::of(scene, spec);
        let ready = gpu.is_ready_for(scene);
        let known = match gpu.supports(spec) {
            Err(error) => Some((false, error.to_string())),
            Ok(()) if let Some(why) = undrawable(scene) => Some((false, why.to_owned())),
            Ok(()) if self.forced => Some((true, "backend = \"gpu\"".to_owned())),
            Ok(()) => None,
        };
        if let Some((gpu, why)) = known {
            if !self.decided.last().is_some_and(|(last, _)| last.like(kind)) {
                let choice = Choice {
                    gpu,
                    pixels: kind.pixels,
                    why,
                    times: None,
                };
                self.decide(kind, choice);
            }
            if gpu && !ready {
                self.want(kind, scene, spec, false);
            }
            return gpu && ready;
        }
        if let Some((_, choice)) = self.decided.iter().find(|(decided, _)| decided.like(kind)) {
            let gpu = choice.gpu;
            if gpu && !ready {
                self.want(kind, scene, spec, false);
            }
            return gpu && ready && self.wanted.is_none();
        }
        self.want(kind, scene, spec, true);
        false
    }
}

/// The CPU's backend as the settings say.
fn cpu(threads: Option<NonZeroUsize>, simd: Option<Limit>) -> CpuBackend {
    let mut cpu = CpuBackend::new();
    if let Some(threads) = threads {
        cpu = cpu.threads(threads);
    }
    if let Some(simd) = simd {
        cpu = cpu.simd(simd);
    }
    cpu
}

impl GpuBackend {
    /// A backend on `shared`'s GPU as `settings` (those of [`Consumer::Raster3d`]) say, checked:
    /// for callers that want the GPU or nothing. Unlike [`AutoBackend`], this waits for the
    /// driver, the shaders and the check.
    ///
    /// # Errors
    ///
    /// Why there is none, or none now.
    pub fn checked(shared: &SharedGpu, settings: &Settings) -> Result<Self, Unavailable> {
        let request = gpu_request(Consumer::Raster3d, settings)
            .ok_or_else(|| Unavailable::GivenUp("backend = \"cpu\"".to_owned()))?;
        prepared(shared, &request, false).map(|gpu| *gpu)
    }
}

/// A backend on `shared`'s GPU, checked; once more if it is tried `again`, as a device may stop
/// working without being lost.
fn prepared(
    shared: &SharedGpu,
    request: &AdapterRequest,
    again: bool,
) -> Result<Box<GpuBackend>, Unavailable> {
    let name = Consumer::Raster3d.name();
    let context = shared.acquire(name, request, &ContextOptions::default())?;
    let make = || -> Result<GpuBackend, String> {
        let gpu = GpuBackend::new(&context).map_err(|error| error.to_string())?;
        Ok(if context.kind() == AdapterKind::Software {
            gpu
        } else {
            gpu.timeout(PATIENCE)
        })
    };
    let named = |why: String| format!("{}: {why}", context.info());
    let mut gpu = match self_checked(shared, &context, make)? {
        Some(gpu) => gpu,
        // It was checked before.
        None => make().map_err(|why| Unavailable::GivenUp(named(why)))?,
    };
    if again && let Err(why) = check_scene(&mut gpu) {
        return Err(Unavailable::GivenUp(named(why)));
    }
    Ok(Box::new(gpu))
}

/// Check once per adapter that `context` draws scenes as the CPU does, with the backend `make`
/// makes, which comes back if it was needed.
pub fn self_checked(
    shared: &SharedGpu,
    context: &GpuContext,
    make: impl Fn() -> Result<GpuBackend, String>,
) -> Result<Option<GpuBackend>, Unavailable> {
    let mut checked = None;
    shared
        .self_check(Consumer::Raster3d.name(), context, |context| {
            let gpu = checked.insert(make()?);
            check(context, gpu)
        })
        .map_err(|unavailable| match unavailable {
            Unavailable::CheckFailed(why) => {
                Unavailable::CheckFailed(format!("{}: {why}", context.info()))
            }
            other => other,
        })?;
    Ok(checked)
}

/// How long the CPU and the GPU take for `scene`: the median of a few frames of each, turn
/// about, so that whatever else the machine does slows both. Cells are read back whole: the same
/// frame again has none that changed, which the next frames of a moving view will have.
fn tried(
    gpu: &mut GpuBackend,
    cpu: &mut CpuBackend,
    scene: &Arc<SceneList>,
    spec: &RenderSpec,
) -> Result<[Duration; 2], RenderError> {
    let mut spec = *spec;
    spec.cells = spec
        .cells
        .map(|options| CellOptions::diff_readback(options, false));
    let mut times = [[Duration::ZERO; TRIALS]; 2];
    for trial in 0..=TRIALS {
        for (at, backend) in [&mut *cpu as &mut dyn RenderBackend, &mut *gpu]
            .into_iter()
            .enumerate()
        {
            std::thread::sleep(REST);
            let started = Instant::now();
            backend.render(scene, &spec)?;
            // The first sends meshes and makes buffers.
            if let Some(trial) = trial.checked_sub(1) {
                times[at][trial] = started.elapsed();
            }
        }
    }
    Ok(times.map(|mut times| {
        times.sort_unstable();
        times[TRIALS / 2]
    }))
}

/// The choice two times make.
fn faster(pixels: u64, times: [Duration; 2]) -> Choice {
    let [cpu, gpu] = times.map(|time| time.as_secs_f64() * 1e3);
    let better = gpu < cpu * WORTH;
    let why = if better {
        format!("faster: {gpu:.1} ms against the CPU's {cpu:.1}")
    } else {
        format!("the GPU is not faster: {gpu:.1} ms against {cpu:.1}")
    };
    Choice {
        gpu: better,
        pixels,
        why,
        times: Some(times),
    }
}

impl RenderBackend for AutoBackend {
    /// The GPU if it draws any view, else the CPU, with the [`Report`] as the detail.
    fn info(&self) -> BackendInfo {
        let report = self.report();
        let gpu = self.adapter.is_some() && report.streams.values().any(|choice| choice.gpu);
        BackendInfo::new(if gpu { "gpu" } else { "cpu" }, report.to_string(), gpu)
    }

    fn supports(&self, spec: &RenderSpec) -> Result<(), RenderError> {
        self.cpu.supports(spec)
    }

    fn submit(&mut self, scene: &Arc<SceneList>, spec: &RenderSpec) -> Result<Ticket, RenderError> {
        self.look();
        let on_gpu = self.on_gpu(scene, spec);
        let mut inner = None;
        if on_gpu && let Gpu::Here(gpu) = &mut self.gpu {
            match gpu.submit(scene, spec) {
                Ok(ticket) => inner = Some(ticket),
                Err(RenderError::Unsupported(_)) => {}
                Err(error) => self.failed(&error.to_string()),
            }
        }
        let gpu = inner.map(|_| self.made);
        let inner = match inner {
            Some(ticket) => ticket,
            None => self.cpu.submit(scene, spec)?,
        };
        self.submitted += 1;
        let ticket = Ticket::new(self.submitted);
        if self.waiting.len() == MAX_WAITING
            && let Some(oldest) = self.waiting.pop_front()
            && let Gpu::Here(gpu) = &mut self.gpu
            && oldest.gpu == Some(self.made)
        {
            gpu.give_up(oldest.inner);
        }
        self.waiting.push_back(Waiting {
            ticket,
            scene: Arc::clone(scene),
            spec: *spec,
            gpu,
            inner,
        });
        Ok(ticket)
    }

    fn collect(&mut self, ticket: Ticket, wait: Wait) -> Result<Option<Rendered>, RenderError> {
        let at = self.waiting.iter().position(|frame| frame.ticket == ticket);
        let Some(frame) = at.and_then(|at| self.waiting.remove(at)) else {
            return Err(RenderError::UnknownTicket);
        };
        let answer = match (&mut self.gpu, frame.gpu) {
            (_, None) => self.cpu.collect(frame.inner, wait),
            (Gpu::Here(gpu), Some(made)) if made == self.made => gpu.collect(frame.inner, wait),
            // It went with its device.
            _ => return self.cpu.render(&frame.scene, &frame.spec).map(Some),
        };
        let collected = match answer {
            Err(error) if frame.gpu.is_some() => {
                self.failed(&error.to_string());
                return self.cpu.render(&frame.scene, &frame.spec).map(Some);
            }
            answer => answer?,
        };
        if collected.is_none() {
            self.waiting.insert(at.unwrap_or(0), frame);
        }
        Ok(collected)
    }
}
