//! Cost of the IPC transport, for `scripts/bench-ipc-transport.sh`:
//!
//! - `frames SIZE COUNT`: a process sends COUNT frames of SIZE bytes over a local socket as fast
//!   as it can, and this one receives them. Allocations, instructions and CPU time are the
//!   receiver's; under `strace -c` (without `-f`) so are the system calls.
//! - `images CONTENT SECONDS`: a real server and a real streaming client in two processes over a
//!   local socket. A stub service answers 30 requests a second with a 1920 x 1080 RGBA image,
//!   converted and encoded as the pane runtime does, and the client converts it back. Reading the
//!   image from a program and drawing it are not included.
//! - `flood`: one second of a terminal flood as grid frames, 60 a second, and the bytes they
//!   take on the wire plain and with each frame codec. No connection is involved.

use std::error::Error;
use std::io::{BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bmux_attach_image_protocol::AttachPaneImageDelta;
use bmux_bench::allocations::{self, Allocations, CountingAllocator};
use bmux_bench::instructions::{CycleCounter, InstructionCounter};
use bmux_client::{BmuxClient, StreamingBmuxClient};
use bmux_image::model::{
    ImageCellSize, ImageDelta, ImagePayload, ImagePixelSize, ImagePosition, ImageProtocol,
    PaneImage,
};
use bmux_ipc::compression::{CompressionCodec, Lz4Codec, ZstdCodec};
use bmux_ipc::frame::{encode_frame, encode_frame_compressed};
use bmux_ipc::transport::{LocalIpcListener, LocalIpcStream};
use bmux_ipc::{Envelope, EnvelopeKind, Event, InvokeServiceKind, IpcEndpoint, encode};
use bmux_server::BmuxServer;
use bmux_terminal_grid::{GridLimits, ReplicaCursor, TerminalGridStream};
use switchy_async::runtime::Builder;
use switchy_uuid::Uuid;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

type Outcome<T = ()> = Result<T, Box<dyn Error>>;

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const FRAMES_PER_SECOND: u32 = 30;

const CAPABILITY: &str = "bench.images";
const INTERFACE: &str = "images/v1";
const OPERATION: &str = "next";

fn main() -> Outcome {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["frames", size, count] => receive_frames(size.parse()?, count.parse()?),
        ["images", content, seconds] => show_images(content, seconds.parse()?),
        ["flood"] => flood(),
        ["send-frames", path, size, count] => {
            send_frames(Path::new(path), size.parse()?, count.parse()?)
        }
        ["serve-images", path, content] => serve_images(Path::new(path), content),
        _ => {
            eprintln!("usage: frames SIZE COUNT | images ui|photo SECONDS | flood");
            std::process::exit(2);
        }
    }
}

/// CPU time of this process, user and kernel.
#[cfg(unix)]
fn cpu_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a writable timespec, which is all the call needs.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &raw mut time) };
    assert_eq!(status, 0, "the process CPU clock is readable");
    Duration::new(
        u64::try_from(time.tv_sec).unwrap(),
        u32::try_from(time.tv_nsec).unwrap(),
    )
}

/// Only the Unix runs are timed.
#[cfg(not(unix))]
const fn cpu_time() -> Duration {
    Duration::ZERO
}

/// What this process used since it was created.
struct Usage {
    cpu: Duration,
    allocations: Allocations,
    instructions: Option<InstructionCounter>,
    cycles: Option<CycleCounter>,
    instructions_before: u64,
    cycles_before: u64,
}

impl Usage {
    /// Counts the calling thread, and those it starts from here once they have exited.
    fn start() -> Self {
        let instructions = InstructionCounter::inherited();
        let cycles = CycleCounter::inherited();
        Self {
            cpu: cpu_time(),
            allocations: allocations::process(),
            instructions_before: instructions.as_ref().map_or(0, InstructionCounter::read),
            cycles_before: cycles.as_ref().map_or(0, CycleCounter::read),
            instructions,
            cycles,
        }
    }

    /// `name=value` pairs for each of `frames` frames.
    #[allow(clippy::cast_precision_loss)] // Shown to a few digits.
    fn per_frame(&self, frames: usize) -> String {
        let per = |total: u64| total as f64 / frames as f64;
        let used = allocations::process().since(self.allocations);
        let instructions = self
            .instructions
            .as_ref()
            .map_or(0, InstructionCounter::read);
        let cycles = self.cycles.as_ref().map_or(0, CycleCounter::read);
        format!(
            "cpu_us={:.2} user_instructions={:.0} user_cycles={:.0} allocations={:.2} \
             allocated_bytes={:.0}",
            (cpu_time() - self.cpu).as_secs_f64() * 1e6 / frames as f64,
            per(instructions - self.instructions_before),
            per(cycles - self.cycles_before),
            per(used.count),
            per(used.bytes),
        )
    }
}

/// A private directory for one run's socket, removed at the end.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Outcome<Self> {
        let path = bmux_test_tmp::root().join(format!("ipc-bench-{}", Uuid::new_v4()));
        bmux_ipc::transport::prepare_private_directory(&path, false)?;
        Ok(Self(path))
    }

    fn socket(&self) -> PathBuf {
        self.0.join("ipc.sock")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// This program again, ended when dropped.
struct Peer(Child);

impl Peer {
    fn start(args: &[&str]) -> Outcome<Self> {
        Ok(Self(
            Command::new(std::env::current_exe()?)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?,
        ))
    }

    /// Wait for the line saying the peer listens.
    fn ready(&mut self) -> Outcome {
        let mut line = String::new();
        let stdout = self.0.stdout.as_mut().ok_or("piped")?;
        // Unbuffered reads: what follows is read by `finish`.
        std::io::BufReader::with_capacity(1, stdout).read_line(&mut line)?;
        if line.trim() == "ready" {
            Ok(())
        } else {
            Err("the peer did not start".into())
        }
    }

    /// Close its input, which tells it to end, and return what it printed.
    fn finish(mut self) -> Outcome<String> {
        drop(self.0.stdin.take());
        let mut report = String::new();
        if let Some(stdout) = &mut self.0.stdout {
            stdout.read_to_string(&mut report)?;
        }
        self.0.wait()?;
        Ok(report.trim().to_owned())
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn receive_frames(size: usize, count: usize) -> Outcome {
    let scratch = Scratch::new()?;
    let socket = scratch.socket();
    // One thread: `strace` without `-f` then counts the receiver alone.
    let runtime = Builder::new_current_thread().build()?;
    let (usage, elapsed) = runtime.block_on(async {
        let listener = LocalIpcListener::bind(&IpcEndpoint::unix_socket(&socket))?;
        let (path, size_arg, count_arg) = (
            socket.to_str().ok_or("path")?,
            size.to_string(),
            count.to_string(),
        );
        let _sender = Peer::start(&["send-frames", path, &size_arg, &count_arg])?;
        let (mut reader, _writer) = listener.accept().await?.into_split();
        // The first frame is not counted: the sender is starting.
        reader.recv_envelope().await?;
        let (usage, started) = (Usage::start(), Instant::now());
        for _ in 0..count {
            let envelope = reader.recv_envelope().await?;
            assert_eq!(envelope.payload.len(), size);
        }
        Ok::<_, Box<dyn Error>>((usage.per_frame(count), started.elapsed()))
    })?;
    println!(
        "frames size={size} count={count} {usage} wall_ms={:.1}",
        elapsed.as_secs_f64() * 1e3
    );
    Ok(())
}

fn send_frames(path: &Path, size: usize, count: usize) -> Outcome {
    let runtime = Builder::new_current_thread().build()?;
    runtime.block_on(async {
        let stream = LocalIpcStream::connect(&IpcEndpoint::unix_socket(path)).await?;
        let (_reader, mut writer) = stream.into_split();
        let frame = encode_frame(&Envelope::new(1, EnvelopeKind::Event, vec![7; size]))?;
        for _ in 0..=count {
            writer.write_raw_frame(&frame).await?;
        }
        Ok(())
    })
}

/// A repeatable pseudo-random sequence.
struct Noise(u32);

impl Noise {
    const fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
}

/// An RGBA image: `ui` is flat panels with glyph-like marks, `photo` a gradient with sensor noise.
fn pixels(content: &str, frame: u32) -> Outcome<Vec<u8>> {
    let mut noise = Noise(0x9e37_79b9 ^ (frame + 1));
    let mut out = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let [red, green, blue] = match content {
                "ui" => {
                    let panel = [[30, 32, 40], [40, 44, 52], [24, 26, 31]][(x / 640) as usize];
                    let text =
                        y % 18 < 12 && x % 9 < 7 && (x / 9 * 31 + y / 18 * 17 + frame) % 5 > 1;
                    // Glyph pixels repeat with the character, as text does.
                    let ink = (x % 9 * 7 + y % 18 * 13 + (x / 9 * 31 + y / 18 * 17) % 60) % 3 == 0;
                    if text && ink { [200, 205, 214] } else { panel }
                }
                "photo" => {
                    let grain = (noise.next() % 9) as u8;
                    let level = |value: u32| u8::try_from(value % 240).unwrap_or(0) + grain;
                    [
                        level(x / 9 + frame),
                        level(y / 5 + frame),
                        level((x + y) / 14 + frame),
                    ]
                }
                _ => return Err("content is ui or photo".into()),
            };
            out.extend([red, green, blue, 255]);
        }
    }
    Ok(out)
}

fn serve_images(path: &Path, content: &str) -> Outcome {
    let pane = Uuid::from_u128(1);
    // Every image differs from the one before it.
    let deltas = (0..4)
        .map(|frame| {
            Ok(ImageDelta {
                added: vec![PaneImage {
                    id: u64::from(frame),
                    protocol: ImageProtocol::KittyGraphics,
                    payload: ImagePayload {
                        raw: Some(pixels(content, frame)?.into()),
                        pixels: None,
                    },
                    position: ImagePosition { row: 0, col: 0 },
                    cell_size: ImageCellSize {
                        rows: 60,
                        cols: 240,
                    },
                    pixel_size: ImagePixelSize {
                        width: WIDTH,
                        height: HEIGHT,
                    },
                }],
                removed: Vec::new(),
                sequence: u64::from(frame) + 1,
            })
        })
        .collect::<Outcome<Vec<_>>>()?;
    let deltas = Arc::new(deltas);
    let served = Arc::new(AtomicUsize::new(0));
    let usage = Usage::start();
    let runtime = Builder::new_multi_thread().enable_all().build()?;
    let served_here = Arc::clone(&served);
    runtime.block_on(async move {
        let endpoint = IpcEndpoint::unix_socket(path);
        let server = BmuxServer::new(endpoint.clone());
        server.register_service_handler(
            CAPABILITY,
            InvokeServiceKind::Query,
            INTERFACE,
            OPERATION,
            move |_route, _context, _payload| {
                let deltas = Arc::clone(&deltas);
                let next = served_here.fetch_add(1, Ordering::Relaxed);
                async move {
                    // As the pane runtime's `attach-pane-images` does.
                    let delta = deltas[next % deltas.len()].to_ipc(pane, None);
                    Ok(serde_json::to_vec(&vec![delta])?)
                }
            },
        )?;
        let listener = LocalIpcListener::bind(&endpoint)?;
        println!("ready");
        std::io::stdout().flush()?;
        let ended = switchy_async::task::spawn_blocking(|| {
            let _ = std::io::stdin().read_to_end(&mut Vec::new());
        });
        switchy_async::select! {
            result = server.run_with_listener(listener, None) => result?,
            _ = ended => {}
        }
        Ok::<_, Box<dyn Error>>(())
    })?;
    // Its threads have ended, so their counts are in.
    drop(runtime);
    println!(
        "server {}",
        usage.per_frame(served.load(Ordering::Relaxed).max(1))
    );
    Ok(())
}

fn show_images(content: &str, seconds: u32) -> Outcome {
    let scratch = Scratch::new()?;
    let socket = scratch.socket();
    let mut server = Peer::start(&["serve-images", socket.to_str().ok_or("path")?, content])?;
    server.ready()?;
    let usage = Usage::start();
    let count = seconds * FRAMES_PER_SECOND;
    let runtime = Builder::new_multi_thread().enable_all().build()?;
    let shown = runtime.block_on(async {
        let endpoint = IpcEndpoint::unix_socket(&socket);
        let client = BmuxClient::connect_with_principal(
            &endpoint,
            Duration::from_secs(30),
            "ipc-bench",
            Uuid::from_u128(2),
        )
        .await?;
        let mut client = StreamingBmuxClient::from_client(client)?;
        let started = Instant::now();
        let mut bytes = 0;
        let mut late = 0;
        for frame in 0..count {
            let due = started + Duration::from_secs(1) * frame / FRAMES_PER_SECOND;
            let now = Instant::now();
            if due > now {
                switchy_async::time::sleep(due - now).await;
            } else {
                late += 1;
            }
            let encoded = client
                .invoke_service_raw(
                    CAPABILITY,
                    InvokeServiceKind::Query,
                    INTERFACE,
                    OPERATION,
                    Vec::new(),
                )
                .await?;
            bytes += encoded.len();
            let deltas: Vec<AttachPaneImageDelta> = serde_json::from_slice(&encoded)?;
            let image = PaneImage::from(&deltas[0].added[0]);
            assert_eq!(
                image.payload.raw.map(|raw| raw.len()),
                Some((WIDTH * HEIGHT * 4) as usize)
            );
        }
        Ok::<_, Box<dyn Error>>((bytes / count as usize, late, started.elapsed()))
    });
    drop(runtime);
    let client = usage.per_frame(count as usize);
    let server = server.finish()?;
    let (bytes, late, elapsed) = match shown {
        Ok(shown) => shown,
        Err(error) => {
            println!("images content={content} failed: {error}\n  {server}");
            return Ok(());
        }
    };
    println!(
        "images content={content} frames={count} fps={:.1} late={late} reply_bytes={bytes}",
        f64::from(count) / elapsed.as_secs_f64()
    );
    println!("  client {client}");
    println!("  {server}");
    Ok(())
}

/// Compiler-like output: paths, numbers and styles, no line like another.
fn build_log(bytes: usize) -> Vec<u8> {
    const WORDS: [&str; 12] = [
        "Compiling",
        "warning:",
        "unused",
        "variable",
        "transport",
        "server",
        "client",
        "frame",
        "reader",
        "module",
        "crate",
        "expected",
    ];
    let mut noise = Noise(0x2545_f491);
    let mut out = Vec::with_capacity(bytes + 256);
    while out.len() < bytes {
        let mut word = || WORDS[noise.next() as usize % WORDS.len()];
        let line = format!(
            "\x1b[1;32m{:>12}\x1b[0m {} {} \x1b[38;5;110m{}\x1b[0m/src/{}.rs:",
            word(),
            word(),
            word(),
            word(),
            word()
        );
        let (row, column) = (noise.next() % 4000, noise.next() % 100);
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(format!("{row}:{column} {:08x}\r\n", noise.next()).as_bytes());
    }
    out
}

fn flood() -> Outcome {
    const PUSHES: usize = 60;
    let codecs: [(&str, Option<&dyn CompressionCodec>); 3] = [
        ("plain", None),
        ("lz4", Some(&Lz4Codec::new())),
        ("zstd-1", Some(&ZstdCodec::with_levels(1, 1))),
    ];
    for (rate, history) in [
        (1 << 20, 0),
        (1 << 20, 1000),
        (16 << 20, 0),
        (16 << 20, 1000),
    ] {
        let output = build_log(rate);
        let mut grid = TerminalGridStream::new(200, 60, GridLimits::default())?;
        let mut cursor = ReplicaCursor::default();
        let frames = output
            .chunks(output.len().div_ceil(PUSHES))
            .map(|output| {
                grid.process(output);
                let mut payload = Vec::new();
                cursor = grid
                    .grid_mut()
                    .write_frame_since(cursor, history, &mut payload)
                    .next;
                let event = Event::PluginBusEvent {
                    kind: "bmux.pane_runtime/attach-paced-frames".into(),
                    payload,
                };
                Ok(Envelope::new(0, EnvelopeKind::Event, encode(&event)?))
            })
            .collect::<Outcome<Vec<_>>>()?;
        for (name, codec) in codecs {
            let usage = Usage::start();
            let mut bytes = 0;
            for frame in &frames {
                bytes += match codec {
                    None => encode_frame(frame)?,
                    Some(codec) => encode_frame_compressed(frame, Some(codec))?,
                }
                .len();
            }
            println!(
                "flood pty_bytes={} history={history} pushes={} codec={name} wire_bytes={bytes} \
                 per push: {}",
                output.len(),
                frames.len(),
                usage.per_frame(frames.len()),
            );
        }
    }
    Ok(())
}
