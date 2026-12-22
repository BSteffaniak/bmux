//! Video export: frames piped as raw RGBA into an `ffmpeg` child, which encodes
//! them on the GPU where that works and on the CPU otherwise.
//!
//! `ffmpeg -encoders` lists what was compiled in, not what this machine can
//! run (a GPU may be missing, faulted, or lack the codec), so every candidate
//! first encodes two frames of the export's own size, under a timeout, which
//! are then decoded. The first one that passes is used.

use bmux_error::{Context, Result};
use bmux_recording_plugin_api::{RecordingExportSettings, RecordingVideoQuality};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use switchy_thread::sync::atomic::{AtomicU64, Ordering};
use switchy_thread::sync::{Arc, Mutex, PoisonError, mpsc};
use switchy_thread::thread::{Builder, JoinHandle, sleep};

/// A trial encode of two frames: long enough to open a GPU on a busy machine,
/// short enough that a hung driver does not hold up the export for long.
const TRIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// An encoder taking no input for this long is stuck, however busy the machine.
const STALL_TIMEOUT: Duration = Duration::from_mins(2);
/// Flushing the frames an encoder holds back, and moving the MP4 index.
const FINISH_TIMEOUT: Duration = Duration::from_mins(10);
/// How long a refused encoder stays refused before it is tried again.
const REFUSED_FOR: Duration = Duration::from_hours(1);
/// Frames on their way to ffmpeg.
const BUFFERS: usize = 3;
/// How much of what ffmpeg wrote to stderr an error quotes.
const DIAGNOSTIC_BYTES: usize = 2000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(super) enum Container {
    Mp4,
    WebM,
}

impl Container {
    pub(super) const fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::WebM => "webm",
        }
    }
}

/// Who runs an encoder. The names are also what the configuration calls them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Family {
    Nvenc,
    Vaapi,
    VideoToolbox,
    Software,
}

impl Family {
    const fn name(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Vaapi => "vaapi",
            Self::VideoToolbox => "videotoolbox",
            Self::Software => "software",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Encoder {
    /// ffmpeg's name for it.
    name: &'static str,
    family: Family,
    /// `WebM` takes AV1 and VP9 only; MP4 is not used for VP9.
    mp4: bool,
    webm: bool,
}

const fn encoder(name: &'static str, family: Family, mp4: bool, webm: bool) -> Encoder {
    Encoder {
        name,
        family,
        mp4,
        webm,
    }
}

/// Every encoder known, in the order tried unless configured otherwise.
const ENCODERS: [Encoder; 12] = [
    encoder("av1_nvenc", Family::Nvenc, true, true),
    encoder("hevc_nvenc", Family::Nvenc, true, false),
    encoder("h264_nvenc", Family::Nvenc, true, false),
    encoder("av1_vaapi", Family::Vaapi, true, true),
    encoder("hevc_vaapi", Family::Vaapi, true, false),
    encoder("h264_vaapi", Family::Vaapi, true, false),
    encoder("vp9_vaapi", Family::Vaapi, false, true),
    encoder("hevc_videotoolbox", Family::VideoToolbox, true, false),
    encoder("h264_videotoolbox", Family::VideoToolbox, true, false),
    encoder("libsvtav1", Family::Software, true, true),
    encoder("libx264", Family::Software, true, false),
    encoder("libvpx-vp9", Family::Software, false, true),
];

impl Encoder {
    /// Whether a configured name means this encoder: its own name, its family,
    /// or `hardware`.
    fn matches(self, selector: &str) -> bool {
        let selector = selector.trim();
        selector.eq_ignore_ascii_case(self.name)
            || selector.eq_ignore_ascii_case(self.family.name())
            || (selector.eq_ignore_ascii_case("hardware") && self.family != Family::Software)
    }

    const fn fits(self, container: Container) -> bool {
        match container {
            Container::Mp4 => self.mp4,
            Container::WebM => self.webm,
        }
    }
}

/// The encoders to try, in order: those `video_encoders` names (all when it is
/// empty) without those `video_encoders_exclude` names.
fn candidates(settings: &RecordingExportSettings, container: Container) -> Vec<Encoder> {
    let known = |selector: &&String| {
        let known = ENCODERS.iter().any(|encoder| encoder.matches(selector));
        if !known {
            switchy_log::warn!(
                encoder = selector.as_str(),
                "recording export: unknown video encoder in the configuration"
            );
        }
        known
    };
    let excluded: Vec<&String> = settings
        .video_encoders_exclude
        .iter()
        .filter(known)
        .collect();
    let mut chosen: Vec<Encoder> = Vec::new();
    if settings.video_encoders.is_empty() {
        chosen.extend(ENCODERS);
    }
    for selector in settings.video_encoders.iter().filter(known) {
        for encoder in ENCODERS {
            if encoder.matches(selector) && !chosen.contains(&encoder) {
                chosen.push(encoder);
            }
        }
    }
    chosen.retain(|encoder| {
        encoder.fits(container) && !excluded.iter().any(|selector| encoder.matches(selector))
    });
    chosen
}

/// A frame's size and how many are shown per second.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(super) struct Shape {
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) fps: u32,
}

impl Shape {
    fn frame_bytes(self) -> usize {
        usize::from(self.width) * usize::from(self.height) * 4
    }
}

/// How to run ffmpeg with an encoder that works.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(super) struct Recipe {
    program: PathBuf,
    /// Everything between the input and the output file.
    arguments: Vec<OsString>,
    /// Before the input.
    device: Option<PathBuf>,
    /// Leave libva to pick the driver from the device, whatever
    /// `LIBVA_DRIVER_NAME` says about the desktop's own GPU.
    forget_vaapi_driver: bool,
    encoder: &'static str,
    container: Container,
    shape: Shape,
}

impl Recipe {
    fn new(
        settings: &RecordingExportSettings,
        encoder: Encoder,
        device: Option<PathBuf>,
        container: Container,
        shape: Shape,
    ) -> Self {
        let arguments = output_arguments(encoder, settings.video_quality, container);
        let forget_vaapi_driver = device.as_deref().is_some_and(|device| {
            crate::platform::render_driver(device).is_some_and(|driver| driver != "nvidia")
        });
        Self {
            program: program(settings),
            arguments: arguments.into_iter().map(OsString::from).collect(),
            device,
            forget_vaapi_driver,
            encoder: encoder.name,
            container,
            shape,
        }
    }

    pub(super) const fn encoder(&self) -> &'static str {
        self.encoder
    }

    fn command(&self, output: &Path) -> Command {
        let mut command = Command::new(&self.program);
        command.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]);
        if let Some(device) = &self.device {
            command.arg("-vaapi_device").arg(device);
        }
        if self.forget_vaapi_driver {
            command.env_remove("LIBVA_DRIVER_NAME");
        }
        // libsvtav1 logs its settings itself; keep its errors.
        command.env("SVT_LOG", "1");
        command
            .args(["-f", "rawvideo", "-pixel_format", "rgba", "-video_size"])
            .arg(format!("{}x{}", self.shape.width, self.shape.height))
            .arg("-framerate")
            .arg(self.shape.fps.to_string())
            .args(["-i", "pipe:0", "-an"])
            .args(&self.arguments)
            .args(["-f", self.container.extension()])
            .arg(output);
        command
    }
}

fn program(settings: &RecordingExportSettings) -> PathBuf {
    settings
        .ffmpeg
        .clone()
        .unwrap_or_else(|| PathBuf::from("ffmpeg"))
}

/// The filter and codec options for `encoder`. Terminal text is thin coloured
/// strokes, which halved chroma smears and strong quantizers ring around, so
/// `Sharp` asks for 4:4:4 where the encoder has it and low quantizers
/// everywhere. `Compatible` is 4:2:0, which every player decodes.
fn output_arguments(
    encoder: Encoder,
    quality: RecordingVideoQuality,
    container: Container,
) -> Vec<&'static str> {
    let sharp = quality == RecordingVideoQuality::Sharp;
    let full_chroma = sharp && matches!(encoder.name, "hevc_nvenc" | "h264_nvenc" | "libx264");
    // Terminals are RGB; say which matrix undoes the conversion. Codecs with
    // halved chroma need even sizes.
    let filter = match (encoder.family, full_chroma) {
        (Family::Vaapi, _) => {
            "pad=ceil(iw/2)*2:ceil(ih/2)*2,scale=out_color_matrix=bt709:out_range=tv,format=nv12,hwupload"
        }
        (_, true) => "scale=out_color_matrix=bt709:out_range=tv,format=yuv444p",
        (_, false) => {
            "pad=ceil(iw/2)*2:ceil(ih/2)*2,scale=out_color_matrix=bt709:out_range=tv,format=yuv420p"
        }
    };
    let mut arguments = vec!["-vf", filter, "-c:v", encoder.name];
    arguments.extend_from_slice(match (encoder.name, sharp) {
        // AV1 quantizers run to 255.
        ("av1_nvenc", true) => &["-preset", "p4", "-rc", "constqp", "-qp", "30"][..],
        ("av1_nvenc", false) => &["-preset", "p4", "-rc", "constqp", "-qp", "80"],
        ("hevc_nvenc" | "h264_nvenc", true) => &["-preset", "p4", "-tune", "lossless"],
        ("hevc_nvenc" | "h264_nvenc", false) => &["-preset", "p4", "-rc", "constqp", "-qp", "18"],
        ("av1_vaapi" | "vp9_vaapi", true) => &["-rc_mode", "CQP", "-global_quality", "30"],
        ("av1_vaapi" | "vp9_vaapi", false) => &["-rc_mode", "CQP", "-global_quality", "80"],
        ("hevc_vaapi" | "h264_vaapi", true) => &["-rc_mode", "CQP", "-global_quality", "8"],
        ("hevc_vaapi" | "h264_vaapi", false) => &["-rc_mode", "CQP", "-global_quality", "18"],
        ("hevc_videotoolbox" | "h264_videotoolbox", true) => &["-q:v", "90"],
        ("hevc_videotoolbox" | "h264_videotoolbox", false) => &["-q:v", "75"],
        ("libsvtav1", true) => &["-preset", "9", "-crf", "12"],
        ("libsvtav1", false) => &["-preset", "9", "-crf", "24"],
        ("libx264", true) => &["-preset", "veryfast", "-qp", "0"],
        ("libx264", false) => &["-preset", "veryfast", "-crf", "16"],
        ("libvpx-vp9", true) => &[
            "-deadline",
            "realtime",
            "-cpu-used",
            "6",
            "-row-mt",
            "1",
            "-b:v",
            "0",
            "-crf",
            "12",
        ],
        (_, _) => &[
            "-deadline",
            "realtime",
            "-cpu-used",
            "6",
            "-row-mt",
            "1",
            "-b:v",
            "0",
            "-crf",
            "24",
        ],
    });
    arguments.extend([
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-color_range",
        "tv",
    ]);
    if container == Container::Mp4 {
        // Players start before the whole file arrived. Apple's want `hvc1`, which
        // drops the headers in the stream for those in the file's index; VAAPI
        // drivers write headers of their own, so the index has the wrong ones.
        arguments.extend(["-movflags", "+faststart"]);
        if encoder.name.starts_with("hevc") && encoder.family != Family::Vaapi {
            arguments.extend(["-tag:v", "hvc1"]);
        }
    }
    arguments
}

/// Encoders tried before in this process, by exactly how they were run, with
/// why they were refused and when.
static TRIED: Mutex<Option<HashMap<Recipe, Option<Refusal>>>> = Mutex::new(None);

/// When an encoder was refused, and why.
type Refusal = (Instant, String);

/// The first allowed encoder that works here, for frames of `shape`; trial
/// files go next to `output`. The error says what was tried.
pub(super) fn select(
    settings: &RecordingExportSettings,
    container: Container,
    shape: Shape,
    output: &Path,
) -> Result<Recipe> {
    let candidates = candidates(settings, container);
    if candidates.is_empty() {
        bmux_error::bail!(
            "the configuration allows no {} encoder",
            container.extension()
        );
    }
    let listed = listed_encoders(&program(settings))?;
    let mut refusals = Vec::new();
    for encoder in candidates {
        if !listed.iter().any(|name| name == encoder.name) {
            refusals.push(format!("{}: not in this ffmpeg", encoder.name));
            continue;
        }
        let devices = match (encoder.family, &settings.vaapi_device) {
            (Family::Vaapi, Some(device)) => vec![Some(device.clone())],
            (Family::Vaapi, None) => crate::platform::vaapi_devices()
                .into_iter()
                .map(Some)
                .collect(),
            _ => vec![None],
        };
        if devices.is_empty() {
            refusals.push(format!("{}: no VAAPI device", encoder.name));
        }
        for device in devices {
            let recipe = Recipe::new(settings, encoder, device, container, shape);
            match try_recipe(&recipe, output) {
                Ok(()) => return Ok(recipe),
                Err(reason) => refusals.push(format!("{}: {reason}", encoder.name)),
            }
        }
    }
    bmux_error::bail!("no video encoder works here ({})", refusals.join("; "))
}

fn try_recipe(recipe: &Recipe, output: &Path) -> Result<(), String> {
    let known = TRIED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .get(recipe)
        .cloned();
    match known {
        Some(None) => return Ok(()),
        Some(Some((when, reason))) if when.elapsed() < REFUSED_FOR => return Err(reason),
        _ => {}
    }
    let result = trial(recipe, output, TRIAL_TIMEOUT).map_err(|error| {
        // One line: it joins the other candidates' reasons.
        format!("{error:#}").replace('\n', " / ")
    });
    let outcome = result
        .as_ref()
        .err()
        .map(|reason| (Instant::now(), reason.clone()));
    if let Err(reason) = &result {
        switchy_log::info!(
            encoder = recipe.encoder,
            reason = reason.as_str(),
            "recording export: video encoder refused"
        );
    }
    TRIED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(recipe.clone(), outcome);
    result
}

/// Encode two different frames into a file that is then removed, and decode
/// them again: a driver may well write what nothing can read.
fn trial(recipe: &Recipe, output: &Path, timeout: Duration) -> Result<()> {
    let limits = Limits {
        stall: timeout,
        finish: timeout,
    };
    let mut video = VideoEncoder::start(recipe, output, limits)?;
    let mut frame = vec![0; recipe.shape.frame_bytes()];
    video.show(&frame, 0)?;
    for (index, byte) in (0_u8..=255).cycle().zip(&mut frame) {
        *byte = index;
    }
    video.show(&frame, 1)?;
    let partial = video.encode_rest(2)?;
    let decoded = decoded_frames(&recipe.program, &partial.0, timeout)?;
    bmux_error::ensure!(decoded == 2, "{decoded} of 2 frames decode");
    Ok(())
}

/// How many frames of `video` the CPU decodes.
fn decoded_frames(program: &Path, video: &Path, timeout: Duration) -> Result<usize> {
    let mut command = Command::new(program);
    command
        .args(["-hide_banner", "-nostdin", "-loglevel", "quiet", "-i"])
        .arg(video)
        // One line a frame, besides comments.
        .args(["-map", "0:v", "-f", "framecrc", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::platform::prepare_export_child(&mut command);
    let mut child = OwnedChild(command.spawn().context("cannot run ffmpeg to decode")?);
    let mut lines = child.0.stdout.take().context("ffmpeg has no output")?;
    // Two frames' lines fit in the pipe, so waiting first cannot block it.
    if child.wait_until(Instant::now() + timeout).is_none() {
        bmux_error::bail!("decoding did not finish within {} s", timeout.as_secs());
    }
    let mut text = String::new();
    lines.read_to_string(&mut text)?;
    Ok(text
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .count())
}

/// Encoder names compiled into `program`.
fn listed_encoders(program: &Path) -> Result<Vec<String>> {
    let mut command = Command::new(program);
    command
        .args(["-hide_banner", "-loglevel", "error", "-encoders"])
        .stdin(Stdio::null());
    crate::platform::prepare_export_child(&mut command);
    let output = command
        .output()
        .with_context(|| format!("cannot run {}", program.display()))?;
    bmux_error::ensure!(
        output.status.success(),
        "{} -encoders failed: {}",
        program.display(),
        output.status
    );
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            words.next()?;
            words.next().map(str::to_string)
        })
        .collect())
}

#[derive(Clone, Copy)]
struct Limits {
    stall: Duration,
    finish: Duration,
}

/// A file being written, removed unless it is kept.
struct PartialFile(PathBuf);

impl PartialFile {
    /// Next to `output`, so keeping it is a rename.
    fn beside(output: &Path) -> Self {
        let mut name = OsString::from(".");
        name.push(output.file_name().unwrap_or_else(|| OsStr::new("export")));
        name.push(format!(".{}.partial", switchy_uuid::Uuid::new_v4()));
        Self(output.with_file_name(name))
    }

    fn keep(self, output: &Path) -> Result<()> {
        std::fs::rename(&self.0, output)
            .with_context(|| format!("failed moving the video to {}", output.display()))
    }
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        // Gone already once kept.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A child that does not outlive its owner.
struct OwnedChild(Child);

impl OwnedChild {
    /// Wait until `deadline`; `None` if it still runs then.
    fn wait_until(&mut self, deadline: Instant) -> Option<ExitStatus> {
        let mut pause = Duration::from_millis(1);
        loop {
            if let Ok(Some(status)) = self.0.try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(50));
        }
    }

    /// Kill it. A child stuck in a driver may not go; it is not waited for
    /// longer than a moment.
    fn kill(&mut self) -> Option<ExitStatus> {
        let _ = self.0.kill();
        self.wait_until(Instant::now() + Duration::from_secs(2))
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            self.kill();
        }
    }
}

/// A frame and how many times in a row it shows.
type Shown = (Vec<u8>, u64);

/// ffmpeg encoding frames into a file beside the output, which appears only
/// once complete.
pub(super) struct VideoEncoder {
    // Declared (so dropped) before the file it writes: closing the input,
    // then ending the child, then removing the file.
    frames: Option<mpsc::Sender<Shown>>,
    child: OwnedChild,
    /// Buffers ffmpeg is done with. Disconnected once the writer stopped.
    free: mpsc::Receiver<Vec<u8>>,
    /// Frames written, to tell a slow encoder from a stuck one.
    written: Arc<AtomicU64>,
    writer: Option<JoinHandle<()>>,
    diagnostics: Option<JoinHandle<String>>,
    /// The frame showing since the given frame number.
    current: Option<(Vec<u8>, u64)>,
    partial: Option<PartialFile>,
    output: PathBuf,
    frame_bytes: usize,
    limits: Limits,
    encoder: &'static str,
}

impl VideoEncoder {
    pub(super) fn new(recipe: &Recipe, output: &Path) -> Result<Self> {
        Self::start(
            recipe,
            output,
            Limits {
                stall: STALL_TIMEOUT,
                finish: FINISH_TIMEOUT,
            },
        )
    }

    fn start(recipe: &Recipe, output: &Path, limits: Limits) -> Result<Self> {
        let partial = PartialFile::beside(output);
        let mut command = recipe.command(&partial.0);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        crate::platform::prepare_export_child(&mut command);
        let mut child = OwnedChild(
            command
                .spawn()
                .with_context(|| format!("cannot run {}", recipe.program.display()))?,
        );
        let input = child.0.stdin.take().context("ffmpeg has no input")?;
        let mut errors = child.0.stderr.take().context("ffmpeg has no stderr")?;
        let diagnostics = Builder::new()
            .name("export-ffmpeg-log".into())
            .spawn(move || last_text(&mut errors))
            .context("failed starting the ffmpeg log reader")?;
        let (frames, incoming) = mpsc::channel::<Shown>();
        let (done, free) = mpsc::channel();
        for _ in 0..BUFFERS {
            // The receiver is right here.
            let _ = done.send(Vec::new());
        }
        let written = Arc::new(AtomicU64::new(0));
        let progress = Arc::clone(&written);
        let writer = Builder::new()
            .name("export-ffmpeg-input".into())
            .spawn(move || {
                crate::platform::lower_export_thread_priority();
                write_frames(input, &incoming, &done, &progress);
            })
            .context("failed starting the ffmpeg writer")?;
        Ok(Self {
            frames: Some(frames),
            child,
            free,
            written,
            writer: Some(writer),
            diagnostics: Some(diagnostics),
            current: None,
            partial: Some(partial),
            output: output.to_path_buf(),
            frame_bytes: recipe.shape.frame_bytes(),
            limits,
            encoder: recipe.encoder,
        })
    }

    /// Show `pixels` from frame number `at` (ascending, from 0) until the next
    /// frame shown.
    pub(super) fn show(&mut self, pixels: &[u8], at: u64) -> Result<()> {
        bmux_error::ensure!(pixels.len() == self.frame_bytes, "wrong frame size");
        self.send_current(at)?;
        let Some(mut buffer) = self.free_buffer()? else {
            return Err(self.failure());
        };
        buffer.clear();
        buffer.extend_from_slice(pixels);
        self.current = Some((buffer, at));
        Ok(())
    }

    /// End after `frames` frames and put the video in its place.
    pub(super) fn finish(mut self, frames: u64) -> Result<()> {
        let output = core::mem::take(&mut self.output);
        self.encode_rest(frames)?.keep(&output)
    }

    /// Send what is left and wait for the encoder to complete its file.
    fn encode_rest(mut self, frames: u64) -> Result<PartialFile> {
        self.send_current(frames)?;
        self.frames = None;
        // The writer drains its frames, then closes the pipe and hangs up.
        while self.free_buffer()?.is_some() {}
        let deadline = Instant::now() + self.limits.finish;
        match self.child.wait_until(deadline) {
            Some(status) if status.success() => self
                .partial
                .take()
                .context("the video was already finished"),
            Some(_) => Err(self.failure()),
            None => {
                self.child.kill();
                bmux_error::bail!(
                    "{} did not finish within {} s",
                    self.encoder,
                    self.limits.finish.as_secs()
                )
            }
        }
    }

    fn send_current(&mut self, until: u64) -> Result<()> {
        let Some((buffer, since)) = self.current.take() else {
            return Ok(());
        };
        let sent = self
            .frames
            .as_ref()
            .is_some_and(|frames| frames.send((buffer, until.saturating_sub(since))).is_ok());
        if sent { Ok(()) } else { Err(self.failure()) }
    }

    /// A buffer to fill; `None` once the writer stopped. Waits for the encoder
    /// as long as it takes frames.
    fn free_buffer(&mut self) -> Result<Option<Vec<u8>>> {
        let mut seen = self.written.load(Ordering::Relaxed);
        loop {
            match self.free.recv_timeout(self.limits.stall) {
                Ok(buffer) => return Ok(Some(buffer)),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let written = self.written.load(Ordering::Relaxed);
                    if written == seen {
                        self.child.kill();
                        bmux_error::bail!(
                            "{} took no frame for {} s",
                            self.encoder,
                            self.limits.stall.as_secs()
                        );
                    }
                    seen = written;
                }
            }
        }
    }

    /// Why ffmpeg stopped early, in its own words.
    fn failure(&mut self) -> bmux_error::Error {
        self.frames = None;
        let status = self
            .child
            .wait_until(Instant::now() + Duration::from_secs(5))
            .or_else(|| self.child.kill());
        let said = status
            .and_then(|_| self.diagnostics.take())
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default();
        let status =
            status.map_or_else(|| "still running".to_string(), |status| status.to_string());
        if said.is_empty() {
            bmux_error::err!("{} stopped ({status})", self.encoder)
        } else {
            bmux_error::err!("{} stopped ({status}): {said}", self.encoder)
        }
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        // The writer waits for frames or for ffmpeg to take one; ending both
        // ends it. Killing first keeps a cancelled export from finishing.
        self.frames = None;
        let ended = matches!(self.child.0.try_wait(), Ok(Some(_))) || self.child.kill().is_some();
        if ended {
            if let Some(writer) = self.writer.take() {
                let _ = writer.join();
            }
            if let Some(reader) = self.diagnostics.take() {
                let _ = reader.join();
            }
        }
    }
}

fn write_frames(
    mut input: ChildStdin,
    frames: &mpsc::Receiver<Shown>,
    done: &mpsc::Sender<Vec<u8>>,
    written: &AtomicU64,
) {
    while let Ok((pixels, times)) = frames.recv() {
        for _ in 0..times {
            if input.write_all(&pixels).is_err() {
                // ffmpeg stopped; hanging up says so.
                return;
            }
            written.fetch_add(1, Ordering::Relaxed);
        }
        if done.send(pixels).is_err() {
            return;
        }
    }
}

/// The end of what `reader` says, whitespace trimmed.
fn last_text(reader: &mut impl Read) -> String {
    let mut kept = Vec::new();
    let mut chunk = [0; 1024];
    while let Ok(count @ 1..) = reader.read(&mut chunk) {
        kept.extend_from_slice(&chunk[..count]);
        let excess = kept.len().saturating_sub(DIAGNOSTIC_BYTES);
        kept.drain(..excess);
    }
    String::from_utf8_lossy(&kept).trim().to_string()
}

#[cfg(test)]
#[path = "video_tests.rs"]
mod tests;
