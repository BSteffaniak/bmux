//! A host over the real files, with output captured and time that passes only by waiting.
#![allow(clippy::disallowed_methods)] // The files of tests.

use std::cell::{Cell, RefCell};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bmux_js_host::{
    Access, FileKind, Host, HostOptions, Limits, NativeSystem, Runner, Stop, Stream, System,
    on_script_thread,
};

/// What a program has written. Who ends one that hangs reads it from another thread.
type Written = Arc<Mutex<Vec<u8>>>;

fn text(written: &Written) -> String {
    let bytes = written.lock().unwrap_or_else(PoisonError::into_inner);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The time after which a program has to end, unless its own limit is longer. All of them take
/// seconds, also on slow machines.
const HANGS: Duration = Duration::from_secs(300);
/// The time that it then has to do so.
const LAST: Duration = Duration::from_secs(60);

thread_local! {
    /// The case that [`check`] runs.
    static CASE: RefCell<String> = const { RefCell::new(String::new()) };
}

#[derive(Default)]
pub struct TestSystem {
    out: Written,
    err: Written,
    time: Cell<Duration>,
    /// How long each look at the clock takes.
    look: Duration,
    /// It has no random bytes.
    is_without_random: bool,
}

/// An argument for a run whose system has no random bytes.
#[allow(dead_code)] // Not every test file needs it.
pub const WITHOUT_RANDOM: &str = "--without-random";

/// An argument for a run in which each look at the clock takes time, for scripts that wait for
/// a time in a loop. The speed of the machine changes nothing.
#[allow(dead_code)] // Not every test file needs it.
pub const SLOW_CLOCK: &str = "--slow-clock";

impl System for TestSystem {
    fn write(&self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        let to = match stream {
            Stream::Out => &self.out,
            Stream::Err => &self.err,
        };
        to.lock().unwrap().extend_from_slice(bytes);
        Ok(())
    }

    fn read(&self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn read_start(&self, path: &Path, limit: usize) -> io::Result<Vec<u8>> {
        NativeSystem::new().read_start(path, limit)
    }

    fn kind(&self, path: &Path) -> Option<FileKind> {
        NativeSystem::new().kind(path)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        NativeSystem::new().canonicalize(path)
    }

    fn link(&self, path: &Path) -> Option<PathBuf> {
        NativeSystem::new().link(path)
    }

    fn wall_ms(&self) -> f64 {
        self.elapsed().as_secs_f64().mul_add(1000.0, 1e12)
    }

    fn elapsed(&self) -> Duration {
        self.time.set(self.time.get() + self.look);
        self.time.get()
    }

    fn sleep(&self, duration: Duration) {
        self.time.set(self.time.get() + duration);
    }

    fn fill_random(&self, bytes: &mut [u8]) -> io::Result<()> {
        if self.is_without_random {
            return Err(io::Error::other("none today"));
        }
        NativeSystem::new().fill_random(bytes)
    }

    fn random_seed(&self) -> u64 {
        1
    }

    fn time_zone(&self) -> Option<String> {
        Some("UTC".to_string())
    }
}

/// Where programs start that name no other directory.
#[allow(dead_code)] // Not every test file needs it.
pub const ROOT: &str = if cfg!(windows) { r"C:\" } else { "/" };

/// `text` without `start`, the start of a path, where paths begin with it. On Windows, the rest of
/// such a path gets the slashes that recordings have. That hides no path that is written as Windows
/// itself would not: with `\\?\` or a `/`, it does not start like that.
#[allow(dead_code)] // Not every test file needs it.
pub fn relative(text: &str, start: &str) -> String {
    if !cfg!(windows) {
        return text.replace(start, "");
    }
    let url = format!("file:///{}", start.replace('\\', "/"));
    let mut text = text.replace(&url, "file://");
    // As it is, and in quotes.
    for (start, separator) in [
        (start.replace('\\', r"\\"), r"\\"),
        (start.to_string(), r"\"),
    ] {
        let mut parts = text.split(&start);
        let mut out = parts.next().unwrap_or_default().to_string();
        for part in parts {
            let end = part.find(['\'', '"', ':', ',', ')', ' ', '\n']);
            let (path, rest) = part.split_at(end.unwrap_or(part.len()));
            out.push_str(&path.replace(separator, "/"));
            out.push_str(rest);
        }
        text = out;
    }
    text
}

/// The text of a recording, whichever line ends a checkout gave it.
#[allow(dead_code)] // Not every test file needs it.
pub fn recording(file: &Path) -> io::Result<String> {
    std::fs::read_to_string(file).map(|text| text.replace("\r\n", "\n"))
}

/// What a program printed and how it ended.
#[derive(Debug)]
pub struct Run {
    pub out: String,
    pub err: String,
    // The corpus compares output only.
    #[allow(dead_code)]
    pub code: u8,
}

/// Runs `program` in a host with `limits`.
pub fn run_with(
    limits: Limits,
    argv: Vec<String>,
    program: impl FnOnce(&mut Host) -> Result<(), Stop> + Send,
) -> Run {
    run_in(Path::new(ROOT), limits, Access::Open, argv, program)
}

/// Runs code from the command line in a working directory.
#[allow(dead_code)] // Not every test file does.
pub fn run_code(code: &str, directory: &Path) -> Run {
    let argv = vec!["bmux".to_string()];
    run_in(directory, Limits::default(), Access::Open, argv, |host| {
        host.run_code(code)
    })
}

/// Runs a file that may reach what `access` says.
#[allow(dead_code)] // Not every test file does.
pub fn run_restricted(file: &Path, access: Access) -> Run {
    let argv = vec!["bmux".to_string(), file.to_string_lossy().into_owned()];
    let directory = file.parent().unwrap();
    run_in(directory, Limits::default(), access, argv, |host| {
        host.run_file(file)
    })
}

#[allow(dead_code)] // Not every test file needs it.
pub fn run_in(
    directory: &Path,
    limits: Limits,
    access: Access,
    argv: Vec<String>,
    program: impl FnOnce(&mut Host) -> Result<(), Stop> + Send,
) -> Run {
    run_by(directory, limits, access, argv, None, program)
}

/// What a program finds that runs scripts by another name, and the argument it needs else.
pub type By = (&'static str, fn() -> Option<String>);

/// [`run_in`] in such a program.
pub fn run_by(
    directory: &Path,
    limits: Limits,
    access: Access,
    argv: Vec<String>,
    by: Option<By>,
    program: impl FnOnce(&mut Host) -> Result<(), Stop> + Send,
) -> Run {
    let case = CASE.with_borrow(Clone::clone);
    let test = std::thread::current().name().unwrap_or("").to_string();
    let name = format!("{test} {case} {}", argv.join(" "));
    // Collecting garbage all the time takes long.
    let is_stress = std::env::var_os("BMUX_JS_GC_STRESS").is_some();
    let hangs = limits.run_time.map_or(HANGS, |time| HANGS.max(time + LAST))
        * if is_stress { 20 } else { 1 };
    on_script_thread(move || {
        let is_slow = argv.iter().any(|argument| argument == SLOW_CLOCK);
        let system = Rc::new(TestSystem {
            look: Duration::from_micros(if is_slow { 10 } else { 0 }),
            is_without_random: argv.iter().any(|argument| argument == WITHOUT_RANDOM),
            ..TestSystem::default()
        });
        let options = HostOptions {
            argv,
            runner: by.map(|(command, find)| Runner::new(command, find)),
            exec_argv: Vec::new(),
            env: vec![
                ("PATH".to_string(), "/bin".to_string()),
                (
                    if cfg!(windows) { "TEMP" } else { "TMPDIR" }.to_string(),
                    bmux_test_tmp::root().to_string_lossy().into_owned(),
                ),
            ],
            directory: directory.to_path_buf(),
            coverage: None,
            limits,
            access,
            vm_modules: false,
            source_maps: false,
            conditions: Vec::new(),
            reads_node_options: false,
            gc_interval: std::env::var("BMUX_JS_GC_STRESS")
                .ok()
                .and_then(|bytes| bytes.parse().ok()),
        };
        let mut host = Host::new(Rc::clone(&system) as Rc<dyn System>, &options);
        // Not a limit of the host: the time of these programs is not that of the machine.
        let (out, err) = (Arc::clone(&system.out), Arc::clone(&system.err));
        let interrupt = host.interrupt_handle();
        let (done, ended) = channel::<()>();
        std::thread::spawn(move || {
            let is_over = |time| ended.recv_timeout(time) != Err(RecvTimeoutError::Timeout);
            if is_over(hangs) {
                return;
            }
            let words = format!("(ended after {hangs:?}, as it hangs: {name})\n");
            err.lock().unwrap().extend_from_slice(words.as_bytes());
            interrupt.store(true, Ordering::Relaxed);
            if is_over(LAST) {
                return;
            }
            // Its thread waits for something itself, so nobody could go on with the tests.
            let last = format!("\n{}{}It did not even end then.\n", text(&out), text(&err));
            // (Not `eprint`, which tests hold back.)
            let _ = io::Write::write_all(&mut io::stderr(), last.as_bytes());
            std::process::exit(101);
        });
        let result = program(&mut host);
        let code = host.finish(result);
        drop(done);
        Run {
            out: text(&system.out),
            err: text(&system.err),
            code,
        }
    })
}

/// Runs a file.
#[allow(dead_code)] // Not every test file does.
pub fn run(file: &Path, arguments: &[&str]) -> Run {
    let argv = ["bmux".to_string(), file.to_string_lossy().into_owned()]
        .into_iter()
        .chain(arguments.iter().map(ToString::to_string))
        .collect();
    run_with(Limits::default(), argv, |host| host.run_file(file))
}

/// Runs programs, and compares what they print with what Node 24 prints: `cases` has `### name`, the program, `---`
/// and the lines, for each of them.
#[allow(dead_code)] // Not every test file does.
#[track_caller]
pub fn check(cases: &str, run: impl Fn(&str) -> Run) {
    let cases = cases.replace("\r\n", "\n");
    let mut wrong = Vec::new();
    for case in cases.split("### ").skip(1) {
        let (name, rest) = case.split_once('\n').unwrap();
        let (program, expected) = rest.split_once("---\n").unwrap();
        CASE.set(name.to_string());
        let run = run(program);
        CASE.take();
        if (run.out.as_str(), run.err.as_str()) != (expected, "") {
            wrong.push(format!(
                "{name}\nprinted:\n{}{}recorded:\n{expected}",
                run.out, run.err
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
