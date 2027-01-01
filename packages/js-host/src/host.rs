//! Running scripts: the runtime, its event loop, module loading and how a run ends.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bmux_js::host::{HostProperty, Rooted, SettledState};
use bmux_js::lexer::SyntaxError;
use bmux_js::value::{Termination, Throw};
use bmux_js::{Gc, JsError, JsResult, Runtime, RuntimeOptions, Value};
use bmux_js_resolve::{Format, Kind, Resolver, is_in_node_modules, path_to_url, shown};

use crate::access::Access;
use crate::builtins::Builtins;
use crate::commonjs::{self, Imported};
use crate::console::{self, Console};
use crate::context::{Context, MAIN, Numbers};
use crate::coverage::Counting;
use crate::held::Held;
use crate::inspect::{InspectOptions, Shows, escape_controls, inspect};
use crate::machine::Machine;
use crate::machine::channel::Channel;
use crate::machine::signals::Signals;
use crate::modules::{self, ModuleFiles, Modules};
use crate::process;
use crate::program::{Program, Runner};
use crate::prompt::PromptState;
use crate::schedule::Shapes;
use crate::source_maps::SourceMaps;
use crate::system::{Stream, System};
use crate::timers::{Callback, Timer, Timers, delay};
use crate::typescript::{self, Code, Unread};
use crate::watching::Told;
use crate::workers::Threads;
use crate::works::Works;

const PRELUDE: &str = include_str!("prelude.js");
/// The name of the prelude in stack traces.
const PRELUDE_NAME: &str = "bmux:prelude";

/// The native stack a script thread needs for the deepest recursion [`Host`] allows.
pub const SCRIPT_STACK_BYTES: usize = 64 << 20;
/// Most nested calls of a script before its `RangeError`.
const MAX_CALL_DEPTH: usize = 10_000;
/// What reporting an error may take: it can run script (an error's `stack` getter).
const REPORT_TIME: Duration = Duration::from_secs(1);
/// How often waiting for work on other threads looks for an interrupt.
const WORK_INTERVAL: Duration = Duration::from_millis(20);
/// The same where an interrupt wakes it.
const LONG_INTERVAL: Duration = Duration::from_secs(3600);

/// Runs `f` on a thread with the native stack scripts may use, and tells the engine so.
///
/// # Panics
///
/// * The thread cannot be started, or `f` panics.
pub fn on_script_thread<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .name("bmux-js".to_string())
            .stack_size(SCRIPT_STACK_BYTES)
            .spawn_scoped(scope, || {
                bmux_js::stack::set_thread_stack(SCRIPT_STACK_BYTES - (64 << 10));
                f()
            })
            .expect("a thread for scripts");
        thread
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// What a script may use.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Memory, in bytes; `None` for no bound.
    pub heap_bytes: Option<usize>,
    /// Time from start to end, waiting included.
    pub run_time: Option<Duration>,
    /// Time without returning to the event loop.
    pub turn_time: Option<Duration>,
}

impl Limits {
    /// The memory bound unless another is asked for.
    pub const DEFAULT_HEAP_BYTES: usize = 1 << 30;
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            heap_bytes: Some(Self::DEFAULT_HEAP_BYTES),
            run_time: None,
            turn_time: None,
        }
    }
}

/// What a script is told about its process, and its limits.
#[derive(Debug, Clone, Default)]
pub struct HostOptions {
    /// `process.argv`: this program first.
    pub argv: Vec<String>,
    /// How it runs scripts, if not by that path.
    pub runner: Option<Runner>,
    /// `process.execArgv`: the options before the script, which `fork` passes on.
    pub exec_argv: Vec<String>,
    /// `process.env`.
    pub env: Vec<(String, String)>,
    /// `process.cwd()`: what the paths of `-e` code are relative to. Absolute.
    pub directory: PathBuf,
    /// The bounds.
    pub limits: Limits,
    /// What the script may reach on the machine.
    pub access: Access,
    /// `vm` has its classes for modules (Node's `--experimental-vm-modules`).
    pub vm_modules: bool,
    /// Stacks show where code comes from that has a source map (Node's `--enable-source-maps`).
    pub source_maps: bool,
    /// Conditions that hold besides the usual ones, in the `exports` and `imports` of packages
    /// (Node's `--conditions`).
    pub conditions: Vec<String>,
    /// `NODE_OPTIONS` counts, also that of threads with variables of their own.
    pub reads_node_options: bool,
    /// The directory for files that tell which parts of the scripts ran, from
    /// [`crate::coverage_directory`]. [`Host::check_coverage`] says whether it can be used.
    pub coverage: Option<PathBuf>,
    /// Collect after every so many bytes allocated, which turns a value the host forgot to
    /// root into a failing test; `None` for the engine's own schedule.
    pub gc_interval: Option<usize>,
}

/// Why a run ended before its event loop did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// `process.exit(code)`.
    Exit(u8),
    /// An uncaught exception, an unhandled rejection or a script that cannot be loaded: the
    /// report for people.
    Error(String),
    /// A time limit passed.
    Time(String),
    /// The memory bound was reached.
    Memory(String),
    /// Nothing is left to run, but the main module still waits.
    Unsettled,
    /// Somebody asked for it ([`Host::interrupt_handle`]).
    Interrupted,
    /// The script's own handler took an exception (`process.on("uncaughtException")`), so only
    /// one turn ended. No run ends with this.
    Handled,
}

/// What the functions scripts call share with the host.
pub struct State {
    /// The way to the operating system.
    pub machine: Rc<Machine>,
    /// This program, as scripts start it.
    pub program: Program,
    /// The channel to the program that started this one, until a script asks for `process`.
    pub channel: RefCell<Option<Channel>>,
    /// The code from the command line.
    pub evaluated_code: RefCell<Option<String>>,
    /// The options for `node:test`: names and values in turn.
    pub test_options: RefCell<Vec<String>>,
    /// Where it goes how often each part of the scripts ran.
    pub counting: Counting,
    /// The files of modules that who started this program heard of.
    pub told: Told,
    /// The most that scripts may hold.
    pub heap_bytes: Option<usize>,
    /// The working directory at the start.
    pub directory: PathBuf,
    /// This thread among those of the program.
    pub threads: Threads,
    /// What `process.chdir` made of it.
    pub current: RefCell<PathBuf>,
    pub resolver: Resolver<ModuleFiles>,
    pub console: RefCell<Console>,
    /// The object that the global `console` is from the start.
    pub global_console: RefCell<Option<Rooted>>,
    pub timers: RefCell<Timers>,
    /// What timer objects are made of, once there is one.
    pub timer_shapes: RefCell<Option<Shapes>>,
    /// What `process.nextTick` queued.
    ticks: RefCell<VecDeque<Callback>>,
    /// When all was there for a script.
    pub ready: Cell<Duration>,
    /// When the event loop began and ended, and how long it waited.
    pub loop_start: Cell<Option<Duration>>,
    pub loop_exit: Cell<Option<Duration>>,
    pub loop_idle: Cell<Duration>,
    /// `process.exit` was called.
    exit: Cell<Option<u8>>,
    /// When the turn that runs has to end.
    pub deadline: Cell<Option<Instant>>,
    /// An exception that ended a microtask.
    fatal: RefCell<Option<(Rooted, Context)>>,
    /// The symbol of the prelude's classes that say how to show their objects.
    pub show: RefCell<Option<Rooted>>,
    /// What else the prelude gives Node's modules: the functions that listen to an event target.
    pub listeners_of: RefCell<Option<Rooted>>,
    /// The prelude's `later`.
    pub later: RefCell<Option<Rooted>>,
    /// The prelude's `extendClones` and `clone`.
    pub extend_clones: RefCell<Option<Rooted>>,
    pub clone_with: RefCell<Option<Rooted>>,
    /// How the prelude names what cannot be copied.
    pub described: RefCell<Option<Rooted>>,
    /// How many listen to a type of event of a target.
    pub count_of: RefCell<Option<Rooted>>,
    /// A copy of a value, as `structuredClone` makes it.
    pub copy_of: RefCell<Option<Rooted>>,
    /// How values are shown unless a script says otherwise (`util.inspect.defaultOptions`).
    pub shown_as: RefCell<InspectOptions>,
    /// The functions of `builtins/process.js` that hear of errors and the end, once it ran.
    pub hooks: RefCell<Option<Rooted>>,
    /// Standard output and error, once `process` is there.
    pub outputs: RefCell<Vec<Rc<process::Output>>>,
    /// What runs on other threads.
    pub works: Works,
    /// What is kept for objects of Node's modules.
    pub held: Rc<Held>,
    /// Whether the file of `NODE_EXTRA_CA_CERTS` was looked at, and a warning given if there is one.
    pub is_extra_told: Cell<bool>,
    /// Node's modules that a script used.
    pub builtins: RefCell<Builtins>,
    /// This.
    me: Weak<Self>,
    /// The name and code compiled last, which a syntax error is in.
    pub compiling: RefCell<(String, Rc<Code>)>,
    /// The scripts whose JavaScript has other columns than their source, by name.
    pub origins: RefCell<BTreeMap<String, Rc<Code>>>,
    pub source_maps: SourceMaps,
    /// What the error of the last TypeScript module that cannot be read says to scripts, and
    /// its report.
    pub unreadable: RefCell<(String, String)>,
    /// The texts of JSON modules by name.
    pub json: RefCell<BTreeMap<String, String>>,
    json_parse: RefCell<Option<Rooted>>,
    /// The functions of `commonjs.js`, once something needed them.
    pub commonjs: RefCell<Option<Rooted>>,
    /// The main file and its `exports`, if it ran without `commonjs.js`.
    pub plain_main: RefCell<Option<(String, Rooted)>>,
    /// What code that is in no file has for `require`, `module` and so on, once used.
    pub evaluated: RefCell<Option<Rooted>>,
    /// The `CommonJS` modules that modules import, by the names of those that stand for them.
    pub imported: RefCell<BTreeMap<String, Imported>>,
    /// The code of `CommonJS` modules that are about to run.
    pub read: RefCell<BTreeMap<PathBuf, Rc<Code>>>,
    /// The `CommonJS` modules that run.
    pub running: RefCell<BTreeSet<PathBuf>>,
    /// Those that were stopped, and so are neither run nor failed.
    pub interrupted: RefCell<BTreeSet<PathBuf>>,
    /// The functions of `internal/module-hooks.js`, while there are hooks.
    pub module_hooks: RefCell<Option<Rooted>>,
    /// ES modules by hooks that `require` runs now, by URL.
    pub given_modules: RefCell<BTreeMap<String, Rc<Code>>>,
    /// The names of modules by hooks that are in no file.
    pub virtual_names: RefCell<BTreeSet<String>>,
    /// The main module's name.
    pub main: RefCell<String>,
    /// The last output did not end its line.
    pub in_line: Cell<bool>,
}

impl Shows for State {
    fn symbol(&self) -> Option<Value> {
        self.show.borrow().as_ref().map(Rooted::value)
    }

    fn caller(&self, rt: &mut Runtime) -> JsResult<Value> {
        let functions = self.shared().builtin(rt, "internal/inspect")?;
        let key = rt.key("custom");
        rt.get_v(&functions, key)
    }
}

impl State {
    /// `value` as text (see [`inspect`]).
    pub fn inspect(
        &self,
        rt: &mut Runtime,
        value: &Value,
        options: &InspectOptions,
    ) -> JsResult<String> {
        inspect(rt, Some(self), value, options)
    }

    /// How values are shown unless a script says otherwise.
    pub fn shown_as(&self) -> InspectOptions {
        self.shown_as.borrow().clone()
    }

    /// This, for functions that keep it.
    ///
    /// # Panics
    ///
    /// * Never: who calls this holds one.
    pub fn shared(&self) -> Rc<Self> {
        self.me.upgrade().expect("a state in use")
    }

    /// Ends the run with `code` once the script stops running.
    pub fn exit(&self, code: u8) {
        self.exit.set(Some(code));
    }

    /// Writes output; a reader that is gone ends the run, as `SIGPIPE` does other programs.
    pub fn write(&self, stream: Stream, bytes: &[u8]) -> JsResult<()> {
        if let Some(last) = bytes.last() {
            self.in_line.set(*last != b'\n');
        }
        match self.machine.write(stream, bytes) {
            Ok(()) => Ok(()),
            // Nobody to tell.
            Err(_) if stream == Stream::Err => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                self.exit(141);
                Err(Throw::Terminate(Termination::Interrupted))
            }
            Err(error) => {
                let text = format!("Cannot write to standard output: {error}\n");
                let _ = self.machine.write(Stream::Err, text.as_bytes());
                self.exit(1);
                Err(Throw::Terminate(Termination::Interrupted))
            }
        }
    }

    /// Calls a function of `builtins/process.js`, if that ran.
    pub fn hook(&self, rt: &mut Runtime, name: &str, args: &[Value]) -> JsResult<Option<Value>> {
        let Some(hooks) = self.hooks.borrow().clone() else {
            return Ok(None);
        };
        let roots = rt.root_table();
        let _kept: Vec<_> = args.iter().map(|arg| roots.root(arg.clone())).collect();
        let key = rt.key(name);
        let function = rt.get_v(&hooks.value(), key)?;
        rt.call(&function, &Value::Undefined, args).map(Some)
    }

    /// `JSON.parse(text)`, whatever scripts did to `JSON`.
    pub fn parse_json(&self, rt: &mut Runtime, text: &str) -> JsResult<Value> {
        let Some(parse) = self.json_parse.borrow().as_ref().map(Rooted::value) else {
            return Ok(Value::Undefined);
        };
        let text = rt.string_value(text);
        rt.call(&parse, &Value::Undefined, &[text])
    }

    /// The value of the JSON file `name`, which contains `text`.
    pub fn parse_json_file(&self, rt: &mut Runtime, text: &str, name: &str) -> JsResult<Value> {
        match self.parse_json(rt, without_mark(text)) {
            Err(Throw::Value(error)) => {
                let message = rt.display_value(&error);
                let message = message.strip_prefix("SyntaxError: ").unwrap_or(&message);
                let message = format!("{name}: {message}");
                Err(Throw::Value(rt.new_error("SyntaxError", &message)))
            }
            result => result,
        }
    }
}

/// Has stacks show places in the source of scripts that were made from it, by the host or by a
/// tool.
fn show_sources(rt: &mut Runtime, state: &Rc<State>) {
    let scripts = Rc::clone(state);
    rt.set_code_origin(move |name, offset| {
        let origins = scripts.origins.borrow();
        origins.get(name).map(|code| code.origin(offset))
    });
    let scripts = Rc::clone(state);
    rt.set_source_maps(move |name, line, column| scripts.place_in_source(name, line, column));
}

fn resolver(machine: &Rc<Machine>, options: &HostOptions) -> Resolver<ModuleFiles> {
    let files = ModuleFiles::new(Rc::clone(machine));
    Resolver::new(files).with_conditions(options.conditions.clone())
}

/// The byte order mark.
pub const MARK: char = '\u{feff}';

/// `source` without a byte order mark.
pub fn without_mark(source: &str) -> &str {
    source.strip_prefix(MARK).unwrap_or(source)
}

/// How the main program is run if it is no ES module.
#[derive(Clone, Copy)]
enum Script<'a> {
    /// The `CommonJS` module in this file.
    File(&'a str),
    /// A script of this name.
    Text(&'a str),
}

/// A runtime with the host's globals, and the event loop of what runs in it.
pub struct Host {
    pub(crate) rt: Runtime,
    pub(crate) state: Rc<State>,
    pub(crate) limits: Limits,
    /// When the run must have ended.
    pub(crate) deadline: Option<Instant>,
    /// When the turn that runs must have ended.
    turn: Option<Instant>,
    /// The state of a prompt, once there is one.
    pub(crate) prompt: PromptState,
    pub(crate) process: Rooted,
    /// The promise of the main module's evaluation.
    pub(crate) main: Option<Rooted>,
}

/// The engine for a script.
fn runtime(machine: &Rc<Machine>, options: &HostOptions) -> Runtime {
    let clock = Rc::clone(machine);
    let mut rt = Runtime::new(RuntimeOptions {
        max_heap_bytes: options.limits.heap_bytes,
        max_call_depth: MAX_CALL_DEPTH,
        clock: Some(Box::new(move || clock.wall_ms())),
        time_zone: machine.time_zone(),
        can_block: true,
        ..RuntimeOptions::default()
    });
    if options.gc_interval.is_some() {
        rt.set_gc_interval(options.gc_interval);
    }
    rt.set_random_seed(machine.random_seed());
    rt.set_rejection_tracking(true);
    rt.set_stacks_replaced(true);
    rt
}

impl Host {
    /// A host for one program.
    #[must_use]
    pub fn new(system: Rc<dyn System>, options: &HostOptions) -> Self {
        Self::on_thread(system, options, Threads::new(options))
    }

    /// A host for one thread of a program.
    pub(crate) fn on_thread(
        system: Rc<dyn System>,
        options: &HostOptions,
        threads: Threads,
    ) -> Self {
        let machine = Rc::new(match threads.may.take() {
            Some(may) => Machine::of_thread(system, may, &options.directory),
            None => Machine::new(system, &options.access, &options.directory),
        });
        let mut rt = runtime(&machine, options);
        let counting = Counting::new(&mut rt, options.coverage.clone());
        let first = options.argv.first().cloned().unwrap_or_default();
        let state = Rc::new_cyclic(|me| State {
            me: Weak::clone(me),
            listeners_of: RefCell::default(),
            later: RefCell::default(),
            extend_clones: RefCell::default(),
            clone_with: RefCell::default(),
            described: RefCell::default(),
            count_of: RefCell::default(),
            copy_of: RefCell::default(),
            shown_as: RefCell::default(),
            hooks: RefCell::default(),
            outputs: RefCell::default(),
            works: Works::default(),
            held: Rc::default(),
            is_extra_told: Cell::default(),
            builtins: RefCell::default(),
            resolver: resolver(&machine, options),
            machine,
            program: Program::new(first, options.runner.clone()),
            channel: RefCell::default(),
            evaluated_code: RefCell::default(),
            test_options: RefCell::default(),
            counting,
            told: Told::default(),
            heap_bytes: options.limits.heap_bytes,
            threads,
            directory: options.directory.clone(),
            current: RefCell::new(options.directory.clone()),
            console: RefCell::default(),
            global_console: RefCell::default(),
            timers: RefCell::default(),
            timer_shapes: RefCell::default(),
            ticks: RefCell::default(),
            ready: Cell::default(),
            loop_start: Cell::default(),
            loop_exit: Cell::default(),
            loop_idle: Cell::default(),
            exit: Cell::new(None),
            deadline: Cell::default(),
            fatal: RefCell::default(),
            show: RefCell::default(),
            compiling: RefCell::default(),
            origins: RefCell::default(),
            source_maps: SourceMaps::new(options.source_maps),
            unreadable: RefCell::default(),
            json: RefCell::default(),
            module_hooks: RefCell::default(),
            given_modules: RefCell::default(),
            virtual_names: RefCell::default(),
            json_parse: RefCell::default(),
            commonjs: RefCell::default(),
            plain_main: RefCell::default(),
            evaluated: RefCell::default(),
            imported: RefCell::default(),
            read: RefCell::default(),
            running: RefCell::default(),
            interrupted: RefCell::default(),
            main: RefCell::default(),
            in_line: Cell::new(false),
        });
        let prelude = install_prelude(&mut rt, &state);
        console::install(&mut rt, &state);
        let process = process::install(&mut rt, &state, options);
        if let Value::Object(process) = process.value() {
            define_next_tick(&mut rt, &state, process);
        }
        complete_later(&mut rt, &state, prelude.as_ref(), &process);
        for global in LATE_GLOBALS {
            define_late_global(&mut rt, &state, *global);
        }
        for name in bmux_web_scripts::STREAM_CLASSES {
            define_late_global(&mut rt, &state, (name, "stream/web", false));
        }
        install_timers(&mut rt, &state);
        rt.offer_prepare_stack_trace();
        rt.set_module_host(Box::new(Modules(Rc::clone(&state))));
        show_sources(&mut rt, &state);
        let meta = Rc::clone(&state);
        rt.set_import_meta_hook(Some(Rc::new(move |rt, object, name| {
            modules::import_meta(&meta, rt, object, name)
        })));
        state.ready.set(state.machine.elapsed());
        Self {
            rt,
            state,
            limits: options.limits.clone(),
            deadline: options.limits.run_time.map(|t| Instant::now() + t),
            turn: None,
            prompt: PromptState::default(),
            process,
            main: None,
        }
    }

    /// The runtime, to add globals to or look into.
    pub const fn runtime(&mut self) -> &mut Runtime {
        &mut self.rt
    }

    /// Setting this from another thread stops what runs with [`Stop::Interrupted`].
    #[must_use]
    pub fn interrupt_handle(&self) -> Arc<AtomicBool> {
        self.rt.interrupt_handle()
    }

    /// Gives the script the channel to the program that started this one: `process.send` and the
    /// like.
    pub fn connect(&mut self, channel: Channel) {
        self.state.channel.replace(Some(channel));
        // A worker of `cluster` shares its ports, whether its script knows of that or not.
        let process = self.process.clone();
        let _ = self.guarded(|rt, state| {
            let env = rt.key("env");
            let env = rt.get_v(&process.value(), env)?;
            let id = rt.key("NODE_UNIQUE_ID");
            if !matches!(rt.get_v(&env, id)?, Value::Undefined) {
                state.builtin(rt, "cluster")?;
            }
            Ok(())
        });
    }

    /// The signals that the script listens for, for a program with a prompt. That has to see to
    /// SIGINT, SIGTERM and SIGHUP until the script has listened for them ([`Signals::takes`]).
    /// After that, SIGINT sets [`Self::interrupt_handle`] and `end`, which should end the
    /// program, is called with the others whenever the script does not listen.
    #[must_use]
    pub fn signals(&self, end: fn(i32)) -> Signals {
        let signals = self.state.machine.signals();
        signals.set_prompt(self.interrupt_handle(), end);
        signals.clone()
    }

    /// Runs a file to the end of its event loop: an ES module or a `CommonJS` module by its
    /// extension (`.mjs`, `.cjs`) or the `"type"` of its `package.json`; without either, a
    /// `CommonJS` module unless only an ES module can contain what it does.
    ///
    /// # Errors
    ///
    /// * The file cannot be read, or the run ends early (see [`Stop`]).
    pub fn run_file(&mut self, path: &Path) -> Result<(), Stop> {
        let refused = |why: &str| {
            let path = escape_controls(&path.to_string_lossy(), false);
            let why = escape_controls(why, false);
            Stop::Error(format!("Cannot run '{path}': {why}"))
        };
        let real = self.state.machine.program_file(path);
        let real = real.map_err(|error| refused(&error.to_string()))?;
        let url = path_to_url(&real).ok_or_else(|| refused("not a Unicode path"))?;
        let hooks = self.state.module_hooks.borrow().clone();
        if let Some(hooks) = hooks {
            return self.run_hooked(&hooks, &real, url.href());
        }
        let source = self.state.read_module(&real);
        let source = source.map_err(|error| refused(&error.to_string()))?;
        let format = self.state.resolver.format(&real);
        let format = format.map_err(|error| refused(&error.message))?;
        if format == Format::Json {
            // Nothing to run, but its syntax is checked.
            self.guarded(|rt, state| {
                state
                    .parse_json(rt, &source)
                    .map(|_| ())
                    .map_err(JsError::from)
            })?;
            return Ok(());
        }
        let script = real.to_string_lossy();
        let has_mark = source.starts_with(MARK);
        let source = without_mark(&source).to_string();
        let unread = |why| match why {
            Unread::Settings(message) => refused(&message),
            Unread::Syntax(error) => Stop::Error(syntax_report(&error, &script, &source)),
        };
        let (code, kind) = match format {
            Format::TypeScript(_) if is_in_node_modules(&real) => {
                return Err(refused("packages cannot have TypeScript files"));
            }
            Format::TypeScript(kind) | Format::JavaScript(kind)
                if typescript::has_elements(&real) =>
            {
                let elements = self.state.read_elements(&real, &source, kind);
                let (code, kind) = elements.map_err(unread)?;
                (code, Some(kind))
            }
            Format::TypeScript(kind) => {
                let code = self.state.read_typescript(&real, &source);
                let code = code.map_err(unread)?;
                let module = code.is_typescript_module().then_some(Kind::Module);
                (code, kind.or(module))
            }
            Format::JavaScript(kind) => (Code::plain(source).marked(has_mark), kind),
            Format::Addon | Format::WebAssembly => {
                return Err(refused("files with this extension cannot be run"));
            }
            _ => (Code::plain(source), None),
        };
        let code = Rc::new(code);
        match self.start(&code, Script::File(&script), url.href(), kind) {
            Ok(None) | Err(Stop::Handled) => {}
            Ok(Some(error)) => return Err(Self::not_compiled(&code, error, &script)),
            Err(stop) => return Err(stop),
        }
        self.run_event_loop()
    }

    /// Runs the main file as hooks that ran before it say.
    fn run_hooked(&mut self, hooks: &Rooted, path: &Path, url: &str) -> Result<(), Stop> {
        let found = self.guarded(|rt, state| {
            let found = state.hooked_main(rt, hooks, path, url);
            found.map_err(JsError::from)
        });
        let program = match found {
            Ok((script, url, Some(program))) => Some((script, url, program)),
            Ok((_, _, None)) | Err(Stop::Handled) => None,
            Err(stop) => return Err(stop),
        };
        if let Some((script, url, commonjs::Program { code, kind })) = program {
            match self.start(&code, Script::File(&script), &url, Some(kind)) {
                Ok(None) | Err(Stop::Handled) => {}
                Ok(Some(error)) => return Err(Self::not_compiled(&code, error, &script)),
                Err(stop) => return Err(stop),
            }
        }
        self.run_event_loop()
    }

    /// Runs source text given on the command line to the end of its event loop, as a script,
    /// or as a module when only a module can contain it. What is no JavaScript is read as
    /// TypeScript.
    ///
    /// # Errors
    ///
    /// * The run ends early (see [`Stop`]).
    pub fn run_code(&mut self, code: &str) -> Result<(), Stop> {
        let (script, module) = self.code_names();
        if self.state.threads.worker.is_none() {
            self.state.evaluated_code.replace(Some(code.to_string()));
        }
        match self.start_code(code, &script, &module) {
            Ok(()) | Err(Stop::Handled) => self.run_event_loop(),
            Err(stop) => Err(stop),
        }
    }

    /// Runs the text of a module, whose address is `name`, to the end of its event loop.
    pub(crate) fn run_module(&mut self, code: &str, name: &str) -> Result<(), Stop> {
        let code = Rc::new(Code::plain(code.to_string()));
        match self.start(&code, Script::Text(name), name, Some(Kind::Module)) {
            Ok(None) | Err(Stop::Handled) => self.run_event_loop(),
            Ok(Some(error)) => Err(Self::not_compiled(&code, error, name)),
            Err(stop) => Err(stop),
        }
    }

    fn start_code(&mut self, code: &str, script: &str, module: &str) -> Result<(), Stop> {
        let plain = Rc::new(Code::plain(code.to_string()));
        if let Some(error) = self.start(&plain, Script::Text(script), module, None)? {
            let code = Rc::new(Self::typescript_instead(&plain, false, error, script)?);
            let kind = code.is_typescript_module().then_some(Kind::Module);
            if let Some(error) = self.start(&code, Script::Text(script), module, kind)? {
                return Err(Self::not_compiled(&code, error, script));
            }
        }
        Ok(())
    }

    /// Runs a script given on the command line like [`Self::run_code`], then prints the value
    /// of its last expression as `console.log` would.
    ///
    /// # Errors
    ///
    /// * The run ends early (see [`Stop`]).
    pub fn print_code(&mut self, code: &str) -> Result<(), Stop> {
        self.state.evaluated_code.replace(Some(code.to_string()));
        match self.print_value(code) {
            Ok(()) | Err(Stop::Handled) => self.run_event_loop(),
            Err(stop) => Err(stop),
        }
    }

    fn print_value(&mut self, code: &str) -> Result<(), Stop> {
        let (script, _) = self.code_names();
        self.guarded(|rt, state| Ok(commonjs::define_globals(rt, state)?))?;
        let now = self.state.machine.elapsed();
        self.state.timers.borrow_mut().begin_round(now);
        let plain = Rc::new(Code::plain(code.to_string()));
        let value = match self.eval(&plain, &script)? {
            Ok(value) => value,
            Err(error) => {
                let code = Rc::new(Self::typescript_instead(&plain, false, error, &script)?);
                self.eval(&code, &script)?
                    .map_err(|error| Self::not_compiled(&code, error, &script))?
            }
        };
        let value = self.rt.root_table().root(value);
        self.checkpoint()?;
        self.guarded(|rt, state| {
            let mut text = console::format(rt, state, Stream::Out, &[value.value()])?;
            text.push('\n');
            state.write(Stream::Out, text.as_bytes())?;
            Ok(())
        })
    }

    /// Evaluates a script. The inner error says why it is none.
    fn eval(&mut self, code: &Rc<Code>, name: &str) -> Result<Result<Value, SyntaxError>, Stop> {
        self.state.compile_next(name, code);
        self.state.works.ids.enter(MAIN);
        self.guarded(|rt, _| match rt.eval_script(code.javascript(), name) {
            Err(JsError::Syntax(error)) => Ok(Err(error)),
            result => result.map(Ok),
        })
    }

    /// Runs the main file as a `CommonJS` module, unless it cannot be one.
    fn run_commonjs(&mut self, code: &Rc<Code>, path: &str) -> Result<Option<SyntaxError>, Stop> {
        self.state.compile_next(path, code);
        self.state.counting.marks(path, code.has_mark());
        self.state.works.ids.enter(MAIN);
        self.guarded(|rt, state| {
            let function = match commonjs::compile(rt, code, path) {
                Err(JsError::Syntax(error)) => return Ok(Some(error)),
                result => result?,
            };
            state.run_main(rt, code, function, path)?;
            Ok(None)
        })
    }

    fn not_compiled(code: &Code, error: SyntaxError, name: &str) -> Stop {
        Stop::Error(syntax_report(
            &code.error_in_source(error),
            name,
            code.source(),
        ))
    }

    /// Code that is no JavaScript, for the reason of `error`, as TypeScript. If it is that
    /// neither, the reading that got further says why. (For `later` see [`Code::typescript`].)
    pub(crate) fn typescript_instead(
        code: &Code,
        later: bool,
        error: SyntaxError,
        name: &str,
    ) -> Result<Code, Stop> {
        match Code::typescript(code.source().to_string(), later) {
            Ok(typescript) if typescript.javascript() != code.source() => Ok(typescript),
            Err(other) if other.offset > error.offset => Err(Self::not_compiled(code, other, name)),
            _ => Err(Self::not_compiled(code, error, name)),
        }
    }

    /// The names of code from the command line: as a script and as a module.
    fn code_names(&self) -> (String, String) {
        let name = if self.state.threads.worker.is_some() {
            "[worker eval]"
        } else {
            "[eval]"
        };
        let module = path_to_url(&self.state.directory.join(name));
        (
            name.to_string(),
            module.map_or_else(|| name.to_string(), |url| url.href().to_string()),
        )
    }

    /// Evaluates the main program and what it queued, unless it does not compile: then the error
    /// is that of the parse that got further. Without a `kind` it is no ES module unless only one
    /// can contain it.
    fn start(
        &mut self,
        code: &Rc<Code>,
        script: Script<'_>,
        module: &str,
        kind: Option<Kind>,
    ) -> Result<Option<SyntaxError>, Stop> {
        // Loading is not part of what the program's timers wait for.
        let now = self.state.machine.elapsed();
        self.state.timers.borrow_mut().begin_round(now);
        let mut script_error = None;
        if kind != Some(Kind::Module) {
            script_error = match script {
                Script::File(path) => self.run_commonjs(code, path)?,
                Script::Text(name) => {
                    self.guarded(|rt, state| Ok(commonjs::define_globals(rt, state)?))?;
                    let error = self.eval(code, name)?.err();
                    if error.is_some() {
                        self.guarded(|rt, _| Ok(commonjs::remove_globals(rt)?))?;
                    }
                    error
                }
            };
            if script_error.is_none() {
                self.checkpoint()?;
                return Ok(None);
            }
            if kind == Some(Kind::CommonJs) {
                return Ok(script_error);
            }
        }
        *self.state.main.borrow_mut() = module.to_string();
        self.state.compile_next(module, code);
        let started = self.guarded(|rt, state| {
            match rt.start_module(code.javascript(), module) {
                // Not one in what it imports.
                Err(JsError::Syntax(error)) if state.compiling.borrow().0 == module => {
                    Ok(Err(error))
                }
                result => result.map(Ok),
            }
        })?;
        let promise = match started {
            Ok(promise) => promise,
            Err(error) => {
                return Ok(Some(match script_error {
                    Some(other) if other.offset > error.offset => other,
                    _ => error,
                }));
            }
        };
        self.main = Some(self.rt.root_table().root(promise));
        // A module runs in a microtask itself: those it queued come before `nextTick`'s.
        self.guarded(|rt, _| rt.run_jobs())?;
        self.checkpoint()?;
        Ok(None)
    }

    /// Runs `f` as one turn: under the time limits, with what ended it early as a [`Stop`]. The
    /// next one begins without an async context.
    pub(crate) fn guarded<T>(
        &mut self,
        f: impl FnOnce(&mut Runtime, &Rc<State>) -> Result<T, JsError>,
    ) -> Result<T, Stop> {
        let turn = self.limits.turn_time.map(|t| Instant::now() + t);
        let deadline = match (turn, self.deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.turn = turn;
        self.state.deadline.set(deadline);
        self.rt.set_deadline(deadline);
        let result = f(&mut self.rt, &self.state);
        self.rt.set_deadline(None);
        let result = self.state.exit.get().map_or_else(
            || result.map_err(|error| self.stop(error)),
            |code| Err(Stop::Exit(code)),
        );
        self.state.works.ids.leave();
        // A handler of an error still ran in the async context that the turn ended in.
        self.rt.set_async_context(&Value::Undefined);
        result
    }

    fn stop(&mut self, error: JsError) -> Stop {
        match error {
            JsError::Thrown { value, .. } => self.unless_handled(value),
            JsError::Syntax(error) => {
                let (name, code) = self.state.compiling.borrow().clone();
                Self::not_compiled(&code, error, &shown(&name))
            }
            JsError::Terminated(Termination::HeapLimit) => {
                let mb = self.limits.heap_bytes.unwrap_or_default() >> 20;
                Stop::Memory(format!(
                    "The script used more memory than its bound ({mb} MB)"
                ))
            }
            JsError::Terminated(_) => {
                let fatal = self.state.fatal.borrow_mut().take();
                match fatal {
                    Some((fatal, context)) => {
                        context.enter(&mut self.rt);
                        self.unless_handled(fatal.value())
                    }
                    None => self.out_of_time().unwrap_or(Stop::Interrupted),
                }
            }
        }
    }

    /// The limit that passed, if one did.
    fn out_of_time(&self) -> Option<Stop> {
        let passed = |at: Option<Instant>| at.is_some_and(|at| Instant::now() >= at);
        if passed(self.deadline) {
            Some(self.run_time_over())
        } else if passed(self.turn) {
            Some(over("One turn of the script ran", self.limits.turn_time))
        } else {
            None
        }
    }

    fn run_time_over(&self) -> Stop {
        over("The script ran", self.limits.run_time)
    }

    /// Gives an exception nothing caught to the script's handler, or reports it.
    fn unless_handled(&mut self, value: Value) -> Stop {
        let value = self.rt.root_table().root(value);
        match self.handled("uncaught", &[value.value()]) {
            Ok(true) => Stop::Handled,
            Ok(false) => self.uncaught(value.value(), "Uncaught"),
            Err(stop) => stop,
        }
    }

    /// Whether the script's handler (a function of `builtins/process.js`) took an error. If it
    /// throws, that is what ends the program.
    fn handled(&mut self, hook: &str, args: &[Value]) -> Result<bool, Stop> {
        if self.state.hooks.borrow().is_none() {
            return Ok(false);
        }
        let turn = self.limits.turn_time.map(|t| Instant::now() + t);
        self.rt
            .set_deadline(turn.into_iter().chain(self.deadline).min());
        let taken = self.state.hook(&mut self.rt, hook, args);
        self.rt.set_deadline(None);
        if let Some(code) = self.state.exit.get() {
            return Err(Stop::Exit(code));
        }
        match taken {
            Ok(taken) => Ok(matches!(taken, Some(Value::Bool(true)))),
            Err(Throw::Value(error)) => Err(self.uncaught(error, "Uncaught")),
            Err(stop) => Err(self.stop(stop.into())),
        }
    }

    /// The report of an exception nothing caught.
    pub(crate) fn uncaught(&mut self, value: Value, label: &str) -> Stop {
        let value = self.rt.root_table().root(value);
        self.rt.set_deadline(Some(Instant::now() + REPORT_TIME));
        let text = self
            .state
            .inspect(&mut self.rt, &value.value(), &self.state.shown_as())
            .unwrap_or_else(|_| "an exception that cannot be shown".to_string());
        self.rt.set_deadline(None);
        // A file that cannot be parsed is shown, before the calls that led there.
        let (message, report) = self.state.unreadable.take();
        let calls = match text.strip_prefix(&format!("SyntaxError: {message}\n")) {
            Some(calls) => Some(format!("\n{calls}")),
            None if text == format!("[SyntaxError: {message}]") => Some(String::new()),
            None => None,
        };
        match calls {
            Some(calls) if !message.is_empty() => Stop::Error(format!("{report}{calls}")),
            _ => Stop::Error(format!("{label} {text}")),
        }
    }

    /// Runs what `process.nextTick` queued and microtasks until none is left, then looks for
    /// errors nothing handled.
    pub(crate) fn checkpoint(&mut self) -> Result<(), Stop> {
        loop {
            self.drain()?;
            let stops = self.unhandled();
            if stops.is_empty() {
                return Ok(());
            }
            let real = stops.into_iter().find(|stop| *stop != Stop::Handled);
            if let Some(stop) = real {
                return Err(stop);
            }
            // The handlers may have queued more.
        }
    }

    /// Runs what `process.nextTick` queued and microtasks until none is left.
    pub(crate) fn drain(&mut self) -> Result<(), Stop> {
        let interrupt = self.rt.interrupt_handle();
        let turn = self.limits.turn_time.map(|t| Instant::now() + t);
        loop {
            loop {
                let tick = self.state.ticks.borrow_mut().pop_front();
                let Some(tick) = tick else {
                    break;
                };
                match self.invoke(&tick) {
                    Ok(()) | Err(Stop::Handled) => {}
                    Err(stop) => return Err(stop),
                }
                // Each may queue the next, too short for the engine to look.
                self.turn = turn;
                if let Some(stop) = self.out_of_time() {
                    return Err(stop);
                }
                if interrupt.swap(false, Ordering::Relaxed) {
                    return Err(Stop::Interrupted);
                }
            }
            match self.guarded(|rt, _| rt.run_jobs()) {
                Ok(()) => {}
                // There can be more of them.
                Err(Stop::Handled) => continue,
                Err(stop) => return Err(stop),
            }
            if self.state.ticks.borrow().is_empty() {
                return Ok(());
            }
        }
    }

    /// Forgets what [`Self::drain`] would run.
    pub(crate) fn forget_queued(&mut self) {
        self.state.ticks.borrow_mut().clear();
        self.rt.clear_jobs();
    }

    /// The reports of errors nothing handled since the last call.
    pub(crate) fn unhandled(&mut self) -> Vec<Stop> {
        // Kept while the reports, which can run script, are made.
        let roots = self.rt.root_table();
        let mut errors: Vec<(Rooted, Option<Rooted>, Context)> = Vec::new();
        for error in self.rt.take_job_errors() {
            errors.push((roots.root(error), None, Context::default()));
        }
        let main = self.main.as_ref().map(Rooted::value);
        let main = main.and_then(|main| self.rt.promise_state_of(&main));
        if let Some(SettledState::Rejected(reason)) = main {
            errors.push((roots.root(reason), None, Context::default()));
            self.main = None;
        }
        // A promise is tracked when it is rejected, and again when a handler comes after all.
        let mut unhandled: Vec<(Option<Gc>, Rooted, Rooted, Context)> = Vec::new();
        for rejection in self.rt.take_rejections() {
            let promise = rejection.promise.as_object();
            if rejection.handled {
                unhandled.retain(|(p, ..)| *p != promise);
            } else {
                let context = Context::of(&self.rt, rejection.context);
                let kept = roots.root(rejection.promise);
                unhandled.push((promise, roots.root(rejection.reason), kept, context));
            }
        }
        for (_, reason, promise, context) in unhandled {
            errors.push((reason, Some(promise), context));
        }
        errors
            .into_iter()
            .map(|(error, promise, context)| {
                // Its listeners run in the context it was thrown or rejected in.
                context.enter(&mut self.rt);
                let stop = match promise {
                    None => self.unless_handled(error.value()),
                    Some(promise) => {
                        match self.handled("unhandled", &[error.value(), promise.value()]) {
                            Ok(true) => Stop::Handled,
                            Ok(false) => self.uncaught(error.value(), "Uncaught (in promise)"),
                            Err(stop) => stop,
                        }
                    }
                };
                Context::default().enter(&mut self.rt);
                stop
            })
            .collect()
    }

    fn call(&mut self, callback: &Callback) -> Result<(), Stop> {
        match self.invoke(callback) {
            Ok(()) | Err(Stop::Handled) => self.checkpoint(),
            Err(stop) => Err(stop),
        }
    }

    fn invoke(&mut self, callback: &Callback) -> Result<(), Stop> {
        let args: Vec<Value> = callback.args.iter().map(Rooted::value).collect();
        let this = callback.this.as_ref().map(Rooted::value);
        let this = this.unwrap_or_default();
        self.guarded(|rt, state| {
            state.works.ids.enter(callback.ids);
            callback.context.enter(rt);
            rt.call_function(&callback.function.value(), &this, &args)
        })
        .map(|_| ())
    }

    /// Runs the timers that are due and the immediates set before them: one round.
    pub(crate) fn run_round(&mut self) -> Result<(), Stop> {
        let now = self.state.machine.elapsed();
        if self.state.loop_start.get().is_none() {
            self.state.loop_start.set(Some(now));
        }
        let mark = {
            let mut timers = self.state.timers.borrow_mut();
            timers.begin_round(now);
            timers.mark()
        };
        loop {
            let now = self.state.machine.elapsed();
            let due = self.state.timers.borrow_mut().take_due(mark, now);
            let Some(callback) = due else {
                break;
            };
            let result = self.call(&callback);
            // One that had to be stopped does not come back.
            let go_on = matches!(result, Ok(()) | Err(Stop::Error(_)));
            self.state.timers.borrow_mut().finish(go_on);
            result?;
        }
        self.finish_works()
    }

    /// Calls the functions that wait for work that is done, and the immediates set before them:
    /// the rest of a round.
    fn finish_works(&mut self) -> Result<(), Stop> {
        let count = self.state.works.count_done();
        if count > 0 {
            let now = self.state.machine.elapsed();
            self.state.timers.borrow_mut().begin_round(now);
        }
        for _ in 0..count {
            match self.guarded(|rt, state| Ok(state.finish_work(rt)?)) {
                Ok(()) | Err(Stop::Handled) => self.checkpoint()?,
                Err(stop) => return Err(stop),
            }
        }
        if !self.state.timers.borrow().has_immediates() {
            return Ok(());
        }
        let last = self.state.timers.borrow().last_id();
        loop {
            let next = self.state.timers.borrow_mut().next_immediate(last);
            let Some(callback) = next else {
                break;
            };
            self.call(&callback)?;
        }
        Ok(())
    }

    /// Runs timers and immediates until none is left.
    ///
    /// # Errors
    ///
    /// * The run ends early (see [`Stop`]).
    pub fn run_event_loop(&mut self) -> Result<(), Stop> {
        // Left over if an exception ended the script itself, but its handler took that.
        self.checkpoint()?;
        loop {
            self.run_rounds()?;
            // What the listeners of `beforeExit` start goes on.
            match self.guarded(|rt, state| Ok(state.hook(rt, "beforeExit", &[])?)) {
                Ok(_) | Err(Stop::Handled) => {}
                Err(stop) => return Err(stop),
            }
            self.checkpoint()?;
            if !self.goes_on() {
                break;
            }
        }
        self.state.loop_exit.set(Some(self.state.machine.elapsed()));
        let waiting = self.main.as_ref().is_some_and(|main| {
            matches!(
                self.rt.promise_state_of(&main.value()),
                Some(SettledState::Pending)
            )
        });
        if waiting {
            return Err(Stop::Unsettled);
        }
        Ok(())
    }

    /// Whether there is anything the event loop waits for.
    fn goes_on(&self) -> bool {
        let timers = self.state.timers.borrow();
        timers.next_due().is_some() || timers.has_immediates() || self.state.works.is_working()
    }

    fn run_rounds(&mut self) -> Result<(), Stop> {
        let interrupt = self.rt.interrupt_handle();
        // Timers that nothing waits for are not called at the end, even when they are due.
        while self.goes_on() {
            // Each round may be too short for the engine to look.
            if interrupt.swap(false, Ordering::Relaxed) {
                return Err(Stop::Interrupted);
            }
            self.run_round()?;
            if self.state.timers.borrow().has_immediates() {
                continue;
            }
            let working = self.state.works.is_working();
            let due = {
                let timers = self.state.timers.borrow();
                if working {
                    timers.next_any()
                } else {
                    timers.next_due()
                }
            };
            let time = due.map(|due| due.saturating_sub(self.state.machine.elapsed()));
            match time {
                None if !working => return Ok(()),
                // It ends when something is done.
                time => self.wait(time.unwrap_or(Duration::MAX))?,
            }
            // Before the timers that became due meanwhile, as in Node.
            if self.state.works.count_done() > 0 {
                self.finish_works()?;
            }
        }
        Ok(())
    }

    /// Until there is something to do: at once, a timer that is due, or work that may be done;
    /// `None` when there is nothing.
    pub(crate) fn next_round(&self) -> Option<Duration> {
        let due = self.state.timers.borrow().next_any();
        let time = due.map(|due| due.saturating_sub(self.state.machine.elapsed()));
        let works = &self.state.works;
        let work = match works.count_done() {
            0 => works.is_heard().then_some(WORK_INTERVAL),
            _ => Some(Duration::ZERO),
        };
        time.into_iter().chain(work).min()
    }

    /// Waits, but not past the end of the run, nor after work is done.
    pub(crate) fn wait(&self, duration: Duration) -> Result<(), Stop> {
        let start = self.state.machine.elapsed();
        let result = self.wait_idle(duration);
        let idle = self.state.machine.elapsed().saturating_sub(start);
        let before = self.state.loop_idle.get();
        self.state.loop_idle.set(before + idle);
        result
    }

    fn wait_idle(&self, duration: Duration) -> Result<(), Stop> {
        if self.state.works.is_heard() {
            return self.wait_for_work(duration);
        }
        let left = self
            .deadline
            .map(|d| d.saturating_duration_since(Instant::now()));
        match left {
            Some(left) if left < duration => {
                self.state.machine.sleep(left);
                Err(self.run_time_over())
            }
            _ => {
                self.state.machine.sleep(duration);
                Ok(())
            }
        }
    }

    fn wait_for_work(&self, duration: Duration) -> Result<(), Stop> {
        let now = Instant::now();
        let start = self.state.machine.elapsed();
        let interrupt = self.rt.interrupt_handle();
        // Who interrupts a worker also wakes it. So idle ones sleep.
        let interval = match self.deadline {
            _ if self.state.threads.worker.is_none() => WORK_INTERVAL,
            Some(at) => at.saturating_duration_since(now),
            None => LONG_INTERVAL,
        };
        loop {
            if interrupt.swap(false, Ordering::Relaxed) {
                return Err(Stop::Interrupted);
            }
            let left = duration.saturating_sub(now.elapsed());
            if self.state.works.wait(left.min(interval)) {
                return Ok(());
            }
            if self.deadline.is_some_and(|at| Instant::now() >= at) {
                return Err(self.run_time_over());
            }
            if left.is_zero() {
                // The clock of the machine may be another.
                let passed = self.state.machine.elapsed().saturating_sub(start);
                self.state.machine.sleep(duration.saturating_sub(passed));
                return Ok(());
            }
        }
    }

    /// Ends the program: reports what stopped it on standard error and returns its exit code.
    ///
    /// Work with files that runs then may still finish, for a moment. What only waits for a
    /// thread is done too, as in Node, unless a limit or a person ended the program.
    ///
    /// The code is `process.exitCode` (0 by default) at the end of the event loop, what
    /// `process.exit` was called with, 1 for uncaught errors, unhandled rejections and the
    /// memory bound, 13 for a main module that waits for nothing (as Node), and 124 for a time
    /// limit (as `timeout`).
    pub fn finish(&mut self, result: Result<(), Stop>) -> u8 {
        let ended = matches!(
            result,
            Err(Stop::Time(_) | Stop::Memory(_) | Stop::Interrupted)
        );
        let code = self.last_words(result);
        self.state.write_coverage(&mut self.rt);
        self.state.threads.stop();
        self.state.machine.signals().forget_all();
        self.state.machine.restore_terminals();
        self.state.works.end(&self.rt, &self.state, !ended);
        code
    }

    fn last_words(&mut self, result: Result<(), Stop>) -> u8 {
        let is_memory = matches!(result, Err(Stop::Memory(_)));
        let (code, report) = match result {
            Ok(()) | Err(Stop::Handled) => {
                let process = self.process.clone();
                let code = self.guarded(|rt, state| {
                    state.hook(rt, "exit", &[])?;
                    Ok(process::chosen_exit_code(rt, &process)?)
                });
                match code {
                    Ok(code) | Err(Stop::Exit(code)) => return code,
                    Err(Stop::Error(report)) => (1, report),
                    Err(Stop::Memory(report)) => {
                        self.tell_end(report, true);
                        return 1;
                    }
                    Err(_) => return 1,
                }
            }
            Err(Stop::Exit(code)) => return code,
            Err(Stop::Error(report) | Stop::Memory(report)) => (1, report),
            Err(Stop::Time(report)) => (124, report),
            Err(Stop::Interrupted) => return 130,
            Err(Stop::Unsettled) => (
                13,
                "The main module waits (top-level await) for something that never happens"
                    .to_string(),
            ),
        };
        self.tell_end(report, is_memory);
        if code == 1 || code == 13 {
            return self.exiting(code);
        }
        code
    }

    /// Tells the script that the program ends with `code`, which it may change.
    fn exiting(&mut self, code: u8) -> u8 {
        let process = self.process.clone();
        let changed = self.guarded(|rt, state| {
            match state.hook(rt, "exit", &[Value::from(u32::from(code))])? {
                Some(_) => Ok(process::chosen_exit_code(rt, &process)?),
                None => Ok(code),
            }
        });
        match changed {
            Ok(code) | Err(Stop::Exit(code)) => code,
            Err(_) => code,
        }
    }
}

/// The end of a run or turn that took longer than `limit`.
fn over(what: &str, limit: Option<Duration>) -> Stop {
    let limit = limit.unwrap_or_default().as_secs_f64();
    Stop::Time(format!("{what} longer than its limit ({limit} s)"))
}

/// The line of an error, and its column in UTF-16 units.
pub fn position(error: &SyntaxError, source: &str) -> (usize, usize) {
    let mut offset = (error.offset as usize).min(source.len());
    while !source.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &source[..offset];
    let start = before.rfind(BREAKS).map_or(0, |at| {
        at + before[at..].chars().next().map_or(0, char::len_utf8)
    });
    let line = before.matches('\n').count() + 1;
    (line, before[start..].encode_utf16().count() + 1)
}

const BREAKS: [char; 4] = ['\n', '\r', '\u{2028}', '\u{2029}'];

/// The source line of an error, and one with a caret under it.
pub fn excerpt(error: &SyntaxError, source: &str) -> String {
    /// Characters of a long line shown on each side of the error.
    const AROUND: usize = 60;
    let mut offset = (error.offset as usize).min(source.len());
    while !source.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &source[..offset];
    let before = before.rsplit(BREAKS).next().unwrap_or(before);
    let after = &source[offset..];
    let after = &after[..after.find(BREAKS).unwrap_or(after.len())];
    let skipped = before.chars().count().saturating_sub(AROUND);
    let before: String = before.chars().skip(skipped).collect();
    let after: String = after.chars().take(AROUND).collect();
    let clean = |text: &str| escape_controls(&text.replace('\t', " "), false);
    let (before, after) = (clean(&before), clean(&after));
    let caret = " ".repeat(crate::inspect::width(&before));
    format!("{before}{after}\n{caret}^")
}

/// `file:line:column`, the source line with a caret under the error, and the message.
pub fn syntax_report(error: &SyntaxError, name: &str, source: &str) -> String {
    let (line, column) = position(error, source);
    let excerpt = excerpt(error, source);
    let kind = if error.too_deep {
        "RangeError"
    } else {
        "SyntaxError"
    };
    format!(
        "{}:{line}:{column}\n{excerpt}\nUncaught {kind}: {}",
        escape_controls(name, false),
        escape_controls(&error.message, false)
    )
}

/// Lets `builtins/process.js` run when a script asks `process` for what it does not have yet.
fn complete_later(rt: &mut Runtime, state: &Rc<State>, prelude: Option<&Rooted>, process: &Rooted) {
    let Some(prelude) = prelude else {
        return;
    };
    let own = state;
    let state = Rc::clone(state);
    let load = rt.create_function("", 0, move |rt, _, _| state.builtin(rt, "process"));
    let load = rt.root_table().root(load);
    let key = rt.key("later");
    let Ok(later) = rt.get_v(&prelude.value(), key) else {
        return;
    };
    let later = rt.root_table().root(later);
    let args = [process.value(), load.value()];
    let ready = rt.call(&later.value(), &Value::Undefined, &args);
    debug_assert!(matches!(ready, Ok(_) | Err(Throw::Terminate(_))));
    process::complete_outputs(rt, own, &later);
}

/// The globals that are made when a script first asks for one, and the module each is from.
/// ([`bmux_web_scripts::STREAM_CLASSES`] are too.)
const LATE_GLOBALS: &[(&str, &str, bool)] = &[
    ("Blob", "internal/web-fetch", false),
    ("BroadcastChannel", "internal/broadcast", false),
    ("Buffer", "buffer", false),
    ("CloseEvent", "internal/web-sockets", false),
    ("Crypto", "internal/webcrypto", false),
    ("CustomEvent", "internal/small-globals", false),
    ("File", "internal/web-fetch", false),
    ("FormData", "internal/web-fetch", false),
    ("Headers", "internal/web-fetch", false),
    ("MessageChannel", "internal/messages", false),
    ("MessageEvent", "internal/messages", false),
    ("MessagePort", "internal/messages", false),
    ("Navigator", "internal/small-globals", false),
    ("Performance", "internal/performance", false),
    ("PerformanceEntry", "internal/performance", false),
    ("PerformanceMark", "internal/performance", false),
    ("PerformanceMeasure", "internal/performance", false),
    ("PerformanceObserver", "internal/performance", false),
    (
        "PerformanceObserverEntryList",
        "internal/performance",
        false,
    ),
    ("Request", "internal/web-fetch", false),
    ("Response", "internal/web-fetch", false),
    ("SubtleCrypto", "internal/webcrypto", false),
    ("WebSocket", "internal/web-sockets", false),
    ("crypto", "internal/webcrypto", true),
    ("fetch", "internal/web-fetch", true),
    ("navigator", "internal/small-globals", true),
    ("performance", "internal/performance", true),
];

/// Defines one of [`LATE_GLOBALS`].
fn define_late_global(
    rt: &mut Runtime,
    state: &Rc<State>,
    (name, module, enumerable): (&'static str, &'static str, bool),
) {
    fn place(rt: &mut Runtime, name: &str, enumerable: bool, value: Value) -> JsResult<()> {
        let property = HostProperty {
            value: Some(value),
            writable: true,
            enumerable,
            configurable: true,
            ..HostProperty::default()
        };
        let global = Value::Object(rt.global_object());
        rt.define_host_property(&global, name, property)
    }
    let state = Rc::clone(state);
    let get = rt.create_function(&format!("get {name}"), 0, move |rt, _, _| {
        let module = state.builtin(rt, module)?;
        let key = rt.key(name);
        let value = rt.get_v(&module, key)?;
        place(rt, name, enumerable, value.clone())?;
        Ok(value)
    });
    let set = rt.create_function(&format!("set {name}"), 1, move |rt, _, args| {
        let value = args.first().cloned().unwrap_or_default();
        place(rt, name, enumerable, value)?;
        Ok(Value::Undefined)
    });
    let property = HostProperty {
        get: Some(get),
        set: Some(set),
        enumerable,
        configurable: true,
        ..HostProperty::default()
    };
    let global = Value::Object(rt.global_object());
    // A new property of a plain object: it cannot fail.
    let _ = rt.define_host_property(&global, name, property);
}

/// Runs the prelude and keeps what the host needs of the built-ins. Returns its result.
fn install_prelude(rt: &mut Runtime, state: &Rc<State>) -> Option<Rooted> {
    let roots = rt.root_table();
    let setup = |rt: &mut Runtime| -> Result<Rooted, JsError> {
        let parse = rt.eval_script("JSON.parse", PRELUDE_NAME)?;
        *state.json_parse.borrow_mut() = Some(roots.root(parse));
        let prelude = roots.root(rt.eval_script(PRELUDE, PRELUDE_NAME)?);
        let natives = rt.new_object();
        let held = roots.root(Value::Object(natives));
        crate::data::install(rt, natives);
        define_next_tick(rt, state, natives);
        define_now(rt, state, natives);
        let modules = Rc::clone(state);
        rt.define_function(natives, "builtin", 1, move |rt, _, args| {
            let name = rt.to_string(&args.first().cloned().unwrap_or_default())?;
            let name = rt.string_text(name);
            modules.builtin(rt, &name)
        });
        let timers = Rc::clone(state);
        rt.define_function(natives, "setBackgroundTimer", 2, move |rt, _, args| {
            let callback = callback(rt, timers.works.ids.next(), args, 2)?;
            let ms = rt.to_number(&args.get(1).cloned().unwrap_or_default())?;
            let timer = Timer {
                callback,
                delay: delay(ms),
                repeat: false,
                held: false,
            };
            let now = timers.machine.elapsed();
            let id = timers.timers.borrow_mut().set(timer, now);
            Ok(Value::from(id))
        });
        let global = Value::Object(rt.global_object());
        let kept =
            rt.call_function(&prelude.value(), &Value::Undefined, &[held.value(), global])?;
        let kept = roots.root(kept);
        for (name, place) in [
            ("show", &state.show),
            ("listenersOf", &state.listeners_of),
            ("later", &state.later),
            ("extendClones", &state.extend_clones),
            ("clone", &state.clone_with),
            ("told", &state.described),
            ("countOf", &state.count_of),
            ("copyOf", &state.copy_of),
        ] {
            let key = rt.key(name);
            let value = rt.get_v(&kept.value(), key)?;
            *place.borrow_mut() = Some(roots.root(value));
        }
        Ok(kept)
    };
    // Only a heap bound too small for the globals themselves stops it, and that stops the
    // script next.
    let ready = setup(rt);
    debug_assert!(
        matches!(ready, Ok(_) | Err(JsError::Terminated(_))),
        "{ready:?}"
    );
    ready.ok()
}

/// Defines `performance.now` on `object`.
fn define_now(rt: &mut Runtime, state: &Rc<State>, object: Gc) {
    let clock = Rc::clone(state);
    rt.define_function(object, "now", 0, move |_, _, _| {
        Ok(Value::Number(
            clock.machine.elapsed().as_secs_f64() * 1000.0,
        ))
    });
}

/// Defines `now` on `object`, and `timeOrigin`: when the program started, on the clock of the day.
pub fn define_clock(rt: &mut Runtime, state: &Rc<State>, object: Gc) {
    define_now(rt, state, object);
    let running = state.machine.elapsed().as_secs_f64() * 1000.0;
    let origin = Value::Number(state.machine.wall_ms() - running);
    let key = rt.key("timeOrigin");
    // A new property of a plain object: it cannot fail.
    let _ = rt.create_data_property(object, key, origin);
}

/// Defines `nextTick` on `object`: the function runs before any microtask that is queued.
pub fn define_next_tick(rt: &mut Runtime, state: &Rc<State>, object: Gc) {
    let state = Rc::clone(state);
    rt.define_function(object, "nextTick", 1, move |rt, _, args| {
        let callback = callback(rt, state.works.ids.next(), args, 1)?;
        state.ticks.borrow_mut().push_back(callback);
        Ok(Value::Undefined)
    });
}

/// The function argument of a scheduling global.
fn callback(rt: &mut Runtime, ids: Numbers, args: &[Value], from: usize) -> JsResult<Callback> {
    let function = args.first().cloned().unwrap_or_default();
    if !rt.is_callable(&function) {
        let shown = inspect(rt, None, &function, &InspectOptions::default())?;
        let error = rt.new_error(
            "TypeError",
            &format!("The callback must be a function, not {shown}"),
        );
        return Err(Throw::Value(error));
    }
    let roots = rt.root_table();
    Ok(Callback {
        function: roots.root(function),
        this: None,
        args: args
            .iter()
            .skip(from)
            .map(|a| roots.root(a.clone()))
            .collect(),
        context: Context::now(rt),
        ids,
    })
}

/// Defines the timer functions and `queueMicrotask`.
fn install_timers(rt: &mut Runtime, state: &Rc<State>) {
    crate::schedule::install(rt, state);
    let global = rt.global_object();
    // Runs a microtask, whose exception ends the program before any later one runs.
    let fatal = Rc::clone(state);
    let run = rt.create_function("", 1, move |rt, _, args| {
        let function = args.first().cloned().unwrap_or_default();
        match rt.call(&function, &Value::Undefined, &[]) {
            Ok(_) => Ok(Value::Undefined),
            Err(Throw::Value(error)) => {
                let context = Context::now(rt);
                *fatal.fatal.borrow_mut() = Some((rt.root_table().root(error), context));
                Err(Throw::Terminate(Termination::Interrupted))
            }
            Err(stop) => Err(stop),
        }
    });
    let run = rt.root_table().root(run);
    rt.define_function(global, "queueMicrotask", 1, move |rt, _, args| {
        let callback = callback(rt, Numbers::default(), args, 1)?;
        rt.enqueue_callback(run.value(), vec![callback.function.value()]);
        Ok(Value::Undefined)
    });
}

#[cfg(test)]
mod tests {
    use super::syntax_report;
    use bmux_js::lexer::SyntaxError;

    #[test]
    fn syntax_errors_point_at_the_source() {
        let source = "let a;\n\tlet \u{1b}b c;\n";
        let error = SyntaxError::new("unexpected token", 14);
        assert_eq!(
            syntax_report(&error, "/a.js", source),
            "/a.js:2:8\n let \\x1Bb c;\n          ^\nUncaught SyntaxError: unexpected token"
        );
    }
}
