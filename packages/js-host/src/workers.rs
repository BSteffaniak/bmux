//! Scripts on threads of their own: `Worker` of `worker_threads`.
//!
//! Each has a runtime, a host and an event loop of its own. Its thread frees them all before it
//! tells of its end, also when it was stopped.

use std::cell::{Cell, RefCell};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_js::{JsError, Value};
use bmux_js_resolve::FileKind;

use crate::access::Access;
use crate::host::{Host, HostOptions, Stop};
use crate::machine::threads::{End, Environment, Group, Half, Letter, Life, Why, stop_all};
use crate::machine::{Allowance, Failure};
use crate::startup::Preload;
use crate::system::{NativeSystem, Stream, System};

/// How long the end of a script waits for those it started. Whoever waits for the system then is
/// left alone.
const END_TIME: Duration = Duration::from_millis(200);

/// What a thread runs.
pub enum Run {
    File(PathBuf),
    /// Source text, as from the command line.
    Code(String),
    /// The source text of a module, and its address.
    Module(String, String),
    /// Module hooks, which another thread asks (`internal/hooks-thread.js`).
    Hooks,
}

/// Everything a thread starts with.
pub struct Job {
    pub options: HostOptions,
    pub may: Allowance,
    pub run: Run,
    pub preload: Vec<Preload>,
    pub id: u32,
    pub name: String,
    /// Where it tells of itself, and hears of its input.
    pub control: Arc<Half>,
    /// The channel of the two scripts.
    pub port: Half,
    pub group: Arc<Group>,
    /// Variables that it shares with who started it.
    pub environment: Option<Arc<Environment>>,
    pub life: Arc<Life>,
}

/// What the script of a thread has of who started it.
pub struct Worker {
    pub id: u32,
    pub name: String,
    pub control: Arc<Half>,
    /// Until the script's first look.
    pub port: RefCell<Option<Half>>,
    /// An error that ends it was told.
    pub is_told: Cell<bool>,
    why: RefCell<Why>,
}

/// The threads that one started. If it fails before its end stops them, they are stopped when it
/// is freed, without waiting for them.
#[derive(Default)]
struct Started(RefCell<Vec<Arc<Life>>>);

impl Drop for Started {
    fn drop(&mut self) {
        for life in self.0.get_mut() {
            life.stop();
        }
    }
}

/// What the threads of a program have to do with each other, for one of them.
#[derive(Default)]
pub struct Threads {
    pub group: Arc<Group>,
    /// Without it, this is the main thread.
    pub worker: Option<Worker>,
    /// Those that this one started, which have not ended as far as it is known.
    started: Started,
    /// What it may do, instead of what its options say, until it has a machine.
    pub may: Cell<Option<Allowance>>,
    /// How messages are written and read, once there are ports.
    pub crossing: RefCell<Option<crate::builtins::threads::Known>>,
    /// Some objects must not be copied, which ones only the scripts know.
    pub asks_all: Cell<bool>,
    /// The variables, if others share them.
    pub environment: RefCell<Option<Arc<Environment>>>,
    /// What threads start with like this one, without arguments, variables and access.
    pub like: HostOptions,
    /// The modules that run before a script.
    pub preload: RefCell<Vec<Preload>>,
    /// The script of this thread is about to run.
    pub has_begun: Cell<bool>,
    /// When the run must have ended.
    pub until: Option<Instant>,
}

impl Threads {
    pub fn new(options: &HostOptions) -> Self {
        let like = HostOptions {
            argv: options.argv.first().cloned().into_iter().collect(),
            runner: options.runner.clone(),
            exec_argv: Vec::new(),
            env: Vec::new(),
            directory: PathBuf::new(),
            limits: options.limits.clone(),
            access: Access::Open,
            vm_modules: options.vm_modules,
            source_maps: options.source_maps,
            conditions: options.conditions.clone(),
            reads_node_options: options.reads_node_options,
            coverage: options.coverage.clone(),
            gc_interval: options.gc_interval,
        };
        Self {
            like,
            until: options.limits.run_time.map(|time| Instant::now() + time),
            ..Self::default()
        }
    }

    /// Adds one that started.
    pub fn add(&self, life: Arc<Life>) {
        let mut started = self.started.0.borrow_mut();
        started.retain(|one| !one.has_ended());
        started.push(life);
    }

    /// Stops those that this one started.
    pub fn stop(&self) {
        stop_all(&self.started.0.take(), END_TIME);
    }
}

/// The machine's system, but what is printed goes to who started the thread.
struct Printing {
    system: NativeSystem,
    to: Arc<Half>,
    most: Option<usize>,
}

impl System for Printing {
    fn write(&self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        let sent = self
            .to
            .send(Letter::Output(stream, bytes.to_vec()), self.most);
        sent.map_err(|_| io::Error::other("more waits than the script may hold"))
    }

    fn read(&self, path: &Path) -> io::Result<String> {
        self.system.read(path)
    }

    fn read_start(&self, path: &Path, limit: usize) -> io::Result<Vec<u8>> {
        self.system.read_start(path, limit)
    }

    fn kind(&self, path: &Path) -> Option<FileKind> {
        self.system.kind(path)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        self.system.canonicalize(path)
    }

    fn link(&self, path: &Path) -> Option<PathBuf> {
        self.system.link(path)
    }

    fn wall_ms(&self) -> f64 {
        self.system.wall_ms()
    }

    fn elapsed(&self) -> Duration {
        self.system.elapsed()
    }

    fn sleep(&self, duration: Duration) {
        self.system.sleep(duration);
    }

    fn fill_random(&self, bytes: &mut [u8]) -> io::Result<()> {
        self.system.fill_random(bytes)
    }

    fn random_seed(&self) -> u64 {
        self.system.random_seed()
    }

    fn time_zone(&self) -> Option<String> {
        self.system.time_zone()
    }
}

/// What a thread does, from its start to its end.
pub fn work(job: Job) {
    let life = Arc::clone(&job.life);
    let control = Arc::clone(&job.control);
    let end = or_panic(move || run(job));
    drop(control.send(Letter::End(end), None));
    life.end();
}

/// What `run` says. If it panics, only this worker failed. (In a program that is built to end at
/// each panic, it does so here, too.)
fn or_panic(run: impl FnOnce() -> End) -> End {
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|panic| {
        let text = panic.downcast_ref::<String>().map(String::as_str);
        let text = text.or_else(|| panic.downcast_ref::<&str>().copied());
        End {
            code: 1,
            why: Why::Error(format!(
                "Error: The thread of a worker failed: {}",
                text.unwrap_or("a panic")
            )),
        }
    })
}

fn run(job: Job) -> End {
    if let Err(why) = bmux_js::heap::try_reserve() {
        return End {
            code: 1,
            why: Why::NotStarted(why),
        };
    }
    let system = Printing {
        system: NativeSystem::new(),
        to: Arc::clone(&job.control),
        most: job.options.limits.heap_bytes,
    };
    let threads = Threads {
        group: job.group,
        worker: Some(Worker {
            id: job.id,
            name: job.name,
            control: job.control,
            port: RefCell::new(Some(job.port)),
            is_told: Cell::default(),
            why: RefCell::default(),
        }),
        environment: RefCell::new(job.environment),
        may: Cell::new(Some(job.may)),
        ..Threads::new(&job.options)
    };
    let mut host = Host::on_thread(Rc::new(system), &job.options, threads);
    let (_, wake) = host.state.works.signal();
    if !job.life.starts(host.interrupt_handle(), wake) {
        return End {
            code: 0,
            why: Why::Told,
        };
    }
    let result = host.run_worker(&job.run, &job.preload);
    let has_begun = host.state.threads.has_begun.get();
    let code = match (&result, host.finish(result.clone())) {
        // As Node has it.
        (Err(Stop::Interrupted), _) => u8::from(has_begun),
        (_, code) => code,
    };
    let why = host.state.threads.worker.as_ref();
    let why = why.map_or_default(|worker| worker.why.take());
    End { code, why }
}

impl Worker {
    /// Keeps why the script ended for who started it, who tells people.
    fn failed(&self, report: String, is_memory: bool) {
        if !self.is_told.get() {
            self.why.replace(if is_memory {
                Why::Memory
            } else {
                Why::Error(report)
            });
        }
    }
}

impl Host {
    fn run_worker(&mut self, run: &Run, preload: &[Preload]) -> Result<(), Stop> {
        self.guarded(|rt, state| {
            let own = state.builtin(rt, "internal/worker")?;
            let key = rt.key("begin");
            let begin = rt.get_v(&own, key)?;
            // Before the other side hears of it: it may stop this one at once.
            state.threads.has_begun.set(true);
            rt.call_function(&begin, &Value::Undefined, &[])?;
            Ok(())
        })?;
        self.preload(preload)?;
        match run {
            Run::File(path) => {
                // (Looking for it only says that there is none.)
                if let Err(Failure::Denied(why)) = self.state.machine.canonicalize(path) {
                    return Err(Stop::Error(format!("Error: {why}")));
                }
                let path = self.program_of(path)?;
                self.run_file(&path)
            }
            Run::Code(code) => self.run_code(code),
            Run::Module(code, name) => self.run_module(code, name),
            Run::Hooks => {
                self.guarded(|rt, state| {
                    let started = state.builtin(rt, "internal/hooks-thread");
                    started.map(|_| ()).map_err(JsError::from)
                })?;
                self.run_event_loop()
            }
        }
    }

    /// Tells people of an error, or who started this thread.
    pub(crate) fn tell_end(&self, report: String, is_memory: bool) {
        if let Some(worker) = &self.state.threads.worker {
            worker.failed(report, is_memory);
            return;
        }
        let report = format!("{report}\n");
        let _ = self.state.machine.write(Stream::Err, report.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// It has no time to end them itself.
    #[test]
    fn a_panic_stops_the_threads_that_the_worker_started() {
        let started = RefCell::new(Vec::new());
        let end = or_panic(|| {
            let mut host = Host::new(Rc::new(NativeSystem::new()), &HostOptions::default());
            let code = "const { Worker } = require('worker_threads');
                const worker = new Worker('setInterval(() => {}, 1000); for (;;);', { eval: true });
                worker.on('online', () => worker.unref());";
            assert_eq!(host.run_code(code), Ok(()));
            started.replace(host.state.threads.started.0.borrow().clone());
            panic!("too bad");
        });
        assert_eq!(end.code, 1);
        let [life] = &started.take()[..] else {
            panic!("no thread");
        };
        life.wait(Instant::now() + Duration::from_secs(60));
        assert!(life.has_ended());
    }

    #[test]
    fn a_panic_is_an_error_of_the_worker() {
        for panics in [(|| panic!("a {}", "b")) as fn() -> End, || panic!("a b")] {
            let End { code, why } = or_panic(panics);
            assert_eq!(code, 1);
            assert!(
                matches!(why, Why::Error(text) if text == "Error: The thread of a worker failed: a b")
            );
        }
    }
}
