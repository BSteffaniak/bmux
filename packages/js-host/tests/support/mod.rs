//! A host over the real files, with output captured and time that passes only by waiting.
#![allow(clippy::disallowed_methods)] // The files of tests.

use std::cell::{Cell, RefCell};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use bmux_js_host::{
    Access, FileKind, Host, HostOptions, Limits, NativeSystem, Stop, Stream, System,
    on_script_thread,
};

#[derive(Default)]
pub struct TestSystem {
    out: RefCell<Vec<u8>>,
    err: RefCell<Vec<u8>>,
    time: Cell<Duration>,
}

impl System for TestSystem {
    fn write(&self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        let to = match stream {
            Stream::Out => &self.out,
            Stream::Err => &self.err,
        };
        to.borrow_mut().extend_from_slice(bytes);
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
        std::fs::canonicalize(path)
    }

    fn link(&self, path: &Path) -> Option<PathBuf> {
        NativeSystem::new().link(path)
    }

    fn wall_ms(&self) -> f64 {
        self.time.get().as_secs_f64().mul_add(1000.0, 1e12)
    }

    fn elapsed(&self) -> Duration {
        self.time.get()
    }

    fn sleep(&self, duration: Duration) {
        self.time.set(self.time.get() + duration);
    }

    fn random_seed(&self) -> u64 {
        1
    }

    fn time_zone(&self) -> Option<String> {
        Some("UTC".to_string())
    }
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
    run_in(Path::new("/"), limits, Access::Open, argv, program)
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

fn run_in(
    directory: &Path,
    limits: Limits,
    access: Access,
    argv: Vec<String>,
    program: impl FnOnce(&mut Host) -> Result<(), Stop> + Send,
) -> Run {
    on_script_thread(move || {
        let system = Rc::new(TestSystem::default());
        let options = HostOptions {
            argv,
            env: vec![
                ("PATH".to_string(), "/bin".to_string()),
                (
                    if cfg!(windows) { "TEMP" } else { "TMPDIR" }.to_string(),
                    bmux_test_tmp::root().to_string_lossy().into_owned(),
                ),
            ],
            directory: directory.to_path_buf(),
            limits,
            access,
            gc_interval: std::env::var("BMUX_JS_GC_STRESS")
                .ok()
                .and_then(|bytes| bytes.parse().ok()),
        };
        let mut host = Host::new(Rc::clone(&system) as Rc<dyn System>, &options);
        let result = program(&mut host);
        let code = host.finish(result);
        let text = |bytes: &RefCell<Vec<u8>>| String::from_utf8(bytes.take()).unwrap();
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
