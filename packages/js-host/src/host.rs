//! Running scripts: the runtime, its event loop, module loading and how a run ends.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bmux_js::host::{Rooted, SettledState};
use bmux_js::lexer::SyntaxError;
use bmux_js::value::{Termination, Throw};
use bmux_js::{Gc, JsError, JsResult, Runtime, RuntimeOptions, Value};

use crate::console::{self, Console};
use crate::inspect::{InspectOptions, escape_controls, inspect};
use crate::process;
use crate::prompt::PromptState;
use crate::resolve::{self, Kind};
use crate::system::{Stream, System};
use crate::timers::{Callback, Timers, delay};
use crate::typescript::{self, Code};

const PRELUDE: &str = include_str!("prelude.js");
/// The name of the prelude in stack traces.
const PRELUDE_NAME: &str = "bmux:prelude";
/// The source of a JSON module: the `import.meta` hook parses its text.
const JSON_MODULE: &str = "export default import.meta.json;";

/// The native stack a script thread needs for the deepest recursion [`Host`] allows.
pub const SCRIPT_STACK_BYTES: usize = 64 << 20;
/// Most nested calls of a script before its `RangeError`.
const MAX_CALL_DEPTH: usize = 10_000;
/// What reporting an error may take: it can run script (an error's `stack` getter).
const REPORT_TIME: Duration = Duration::from_secs(1);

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
    /// `process.argv`.
    pub argv: Vec<String>,
    /// `process.env`.
    pub env: Vec<(String, String)>,
    /// `process.cwd()`: what the paths of `-e` code are relative to. Absolute.
    pub directory: PathBuf,
    /// The bounds.
    pub limits: Limits,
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
}

/// What the functions scripts call share with the host.
pub struct State {
    pub system: Rc<dyn System>,
    /// The working directory.
    directory: PathBuf,
    pub console: RefCell<Console>,
    pub timers: RefCell<Timers>,
    /// What `process.nextTick` queued.
    ticks: RefCell<VecDeque<Callback>>,
    /// `process.exit` was called.
    exit: Cell<Option<u8>>,
    /// An exception that ended a microtask.
    fatal: RefCell<Option<Rooted>>,
    /// The symbol of the prelude's classes that say how to show their objects.
    show: RefCell<Option<Rooted>>,
    /// The name and code compiled last, which a syntax error is in.
    pub compiling: RefCell<(String, Rc<Code>)>,
    /// What the error of the last TypeScript module that cannot be read says to scripts, and
    /// its report.
    unreadable: RefCell<(String, String)>,
    /// The texts of JSON modules by name.
    json: RefCell<BTreeMap<String, String>>,
    json_parse: RefCell<Option<Rooted>>,
    /// The main module's name.
    main: RefCell<String>,
    /// The last output did not end its line.
    pub in_line: Cell<bool>,
}

impl State {
    /// `value` as text (see [`inspect`]).
    pub fn inspect(
        &self,
        rt: &mut Runtime,
        value: &Value,
        options: &InspectOptions,
    ) -> JsResult<String> {
        let show = self.show.borrow().clone();
        inspect(rt, show.as_ref(), value, options)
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
        match self.system.write(stream, bytes) {
            Ok(()) => Ok(()),
            // Nobody to tell.
            Err(_) if stream == Stream::Err => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                self.exit(141);
                Err(Throw::Terminate(Termination::Interrupted))
            }
            Err(error) => {
                let text = format!("Cannot write to standard output: {error}\n");
                let _ = self.system.write(Stream::Err, text.as_bytes());
                self.exit(1);
                Err(Throw::Terminate(Termination::Interrupted))
            }
        }
    }

    /// `JSON.parse(text)`, whatever scripts did to `JSON`.
    fn parse_json(&self, rt: &mut Runtime, text: &str) -> JsResult<Value> {
        let Some(parse) = self.json_parse.borrow().as_ref().map(Rooted::value) else {
            return Ok(Value::Undefined);
        };
        let text = rt.string_value(text);
        rt.call(&parse, &Value::Undefined, &[text])
    }

    /// Resolves and reads a module: its name and source.
    fn load(&self, specifier: &str, referrer: &str) -> Result<(String, String), String> {
        // Code that is in no file imports from the working directory.
        let beside = referrer.starts_with('[').then(|| {
            let file = resolve::path_to_url(&self.directory.join(referrer));
            file.map_or_else(|| referrer.to_string(), |url| url.href().to_string())
        });
        let mut url = resolve::resolve(specifier, beside.as_deref().unwrap_or(referrer))?;
        let path = resolve::url_to_path(&url)?;
        let from = || format!("imported from {}", resolve::shown(referrer));
        let by_typescript =
            beside.is_some() || typescript::is_typescript(Path::new(&resolve::shown(referrer)));
        let (real, source) = self
            .read_module(&path)
            .or_else(|error| {
                let others = if by_typescript {
                    typescript::other_files(&path)
                } else {
                    Vec::new()
                };
                let other = others.iter().find_map(|other| self.read_module(other).ok());
                other.ok_or(error)
            })
            .map_err(|error| {
                let (path, from) = (path.display(), from());
                error.map_or_else(
                    || format!("Cannot find module '{path}' {from}"),
                    |e| format!("Cannot read module '{path}' {from}: {e}"),
                )
            })?;
        if let Some(real) = resolve::path_to_url(&real) {
            url.set_pathname(real.pathname());
        }
        if resolve::kind_by_extension(&real) == Some(Kind::Script) {
            return Err(format!(
                "CommonJS modules cannot be imported: '{}' {}",
                path.display(),
                from()
            ));
        }
        if typescript::has_elements(&real) {
            return Err(format!(
                "JSX is not supported: '{}' {}",
                path.display(),
                from()
            ));
        }
        let name = url.href().to_string();
        let code = if real.extension().is_some_and(|e| e == "json") {
            self.json.borrow_mut().insert(name.clone(), source);
            Code::plain(JSON_MODULE.to_string())
        } else if typescript::is_typescript(&real) {
            let source = without_mark(&source).to_string();
            Code::typescript(source.clone(), false).map_err(|error| {
                let (line, column) = position(&error, &source);
                let file = real.display();
                let message = format!("{file}:{line}:{column}: {}", error.message);
                let report = syntax_report(&error, &file.to_string(), &source);
                *self.unreadable.borrow_mut() = (message.clone(), report);
                message
            })?
        } else {
            Code::plain(without_mark(&source).to_string())
        };
        let javascript = code.javascript().to_string();
        *self.compiling.borrow_mut() = (name.clone(), Rc::new(code));
        Ok((name, javascript))
    }

    /// The real path and the text of a module's file. The error is `None` if there is no file.
    fn read_module(&self, path: &Path) -> Result<(PathBuf, String), Option<std::io::Error>> {
        let real = self.system.canonicalize(path).map_err(|_| None)?;
        let source = self.system.read(&real).map_err(Some)?;
        Ok((real, source))
    }

    /// Adds `dirname`, `filename`, `main` and `resolve` to a module's `import.meta`.
    fn import_meta(&self, rt: &mut Runtime, meta: Gc, name: &str) -> JsResult<()> {
        let set = |rt: &mut Runtime, key: &str, value: Value| {
            let key = rt.key(key);
            rt.create_data_property(meta, key, value).map(|_| ())
        };
        let json = self.json.borrow_mut().remove(name);
        if let Some(text) = json {
            let value = match self.parse_json(rt, &text) {
                Ok(value) => value,
                Err(Throw::Value(error)) => {
                    let message = rt.display_value(&error);
                    let message = message.strip_prefix("SyntaxError: ").unwrap_or(&message);
                    let message = format!("{}: {message}", resolve::shown(name));
                    return Err(Throw::Value(rt.new_error("SyntaxError", &message)));
                }
                Err(stop) => return Err(stop),
            };
            return set(rt, "json", value);
        }
        let file = PathBuf::from(resolve::shown(name));
        if file.is_absolute() {
            let directory = file.parent().unwrap_or(&file).to_string_lossy();
            let directory = rt.string_value(&directory);
            set(rt, "dirname", directory)?;
            let file = rt.string_value(&file.to_string_lossy());
            set(rt, "filename", file)?;
        }
        let main = *self.main.borrow() == name;
        set(rt, "main", Value::Bool(main))?;
        let referrer = name.to_string();
        let resolve = rt.create_function("resolve", 1, move |rt, _, args| {
            let specifier = rt.to_string(&args.first().cloned().unwrap_or_default())?;
            let specifier = rt.string_text(specifier);
            match resolve::resolve(&specifier, &referrer) {
                Ok(url) => Ok(rt.string_value(url.href())),
                Err(message) => Err(Throw::Value(rt.new_error("Error", &message))),
            }
        });
        set(rt, "resolve", resolve)
    }
}

/// `source` without a byte order mark.
fn without_mark(source: &str) -> &str {
    source.strip_prefix('\u{feff}').unwrap_or(source)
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
    process: Rooted,
    /// The promise of the main module's evaluation.
    main: Option<Rooted>,
}

impl Host {
    /// A host for one program.
    #[must_use]
    pub fn new(system: Rc<dyn System>, options: &HostOptions) -> Self {
        let clock = Rc::clone(&system);
        let mut rt = Runtime::new(RuntimeOptions {
            max_heap_bytes: options.limits.heap_bytes,
            max_call_depth: MAX_CALL_DEPTH,
            clock: Some(Box::new(move || clock.wall_ms())),
            time_zone: system.time_zone(),
            ..RuntimeOptions::default()
        });
        if options.gc_interval.is_some() {
            rt.set_gc_interval(options.gc_interval);
        }
        rt.set_random_seed(system.random_seed());
        rt.set_rejection_tracking(true);
        let state = Rc::new(State {
            system,
            directory: options.directory.clone(),
            console: RefCell::default(),
            timers: RefCell::default(),
            ticks: RefCell::default(),
            exit: Cell::new(None),
            fatal: RefCell::default(),
            show: RefCell::default(),
            compiling: RefCell::default(),
            unreadable: RefCell::default(),
            json: RefCell::default(),
            json_parse: RefCell::default(),
            main: RefCell::default(),
            in_line: Cell::new(false),
        });
        install_prelude(&mut rt, &state);
        console::install(&mut rt, &state);
        let process = process::install(&mut rt, &state, options);
        if let Value::Object(process) = process.value() {
            define_next_tick(&mut rt, &state, process);
        }
        install_timers(&mut rt, &state);
        let loader = Rc::clone(&state);
        rt.set_module_loader(Box::new(move |specifier, referrer| {
            loader.load(specifier, referrer)
        }));
        let meta = Rc::clone(&state);
        rt.set_import_meta_hook(Some(Rc::new(move |rt, object, name| {
            meta.import_meta(rt, object, name)
        })));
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

    /// Runs a file to the end of its event loop: a module or a script by its extension (`.mjs`,
    /// `.cjs`) or the `"type"` of the nearest `package.json`; without either, a script unless
    /// only a module can contain what it does.
    ///
    /// # Errors
    ///
    /// * The file cannot be read, or the run ends early (see [`Stop`]).
    pub fn run_file(&mut self, path: &Path) -> Result<(), Stop> {
        let failed = |e: std::io::Error| {
            let path = escape_controls(&path.to_string_lossy(), false);
            Stop::Error(format!("Cannot run '{path}': {e}"))
        };
        let real = self.state.system.canonicalize(path).map_err(failed)?;
        let url = resolve::path_to_url(&real).ok_or_else(|| {
            Stop::Error(format!(
                "Cannot run '{}': not a Unicode path",
                real.display()
            ))
        })?;
        if typescript::has_elements(&real) {
            let path = escape_controls(&path.to_string_lossy(), false);
            return Err(Stop::Error(format!(
                "Cannot run '{path}': JSX is not supported"
            )));
        }
        let source = self.state.system.read(&real).map_err(failed)?;
        let kind = match resolve::kind_by_extension(&real) {
            Some(kind) => kind,
            None => self.package_kind(&real)?,
        };
        if real.extension().is_some_and(|e| e == "json") {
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
        let source = without_mark(&source).to_string();
        let code = if typescript::is_typescript(&real) {
            Code::typescript(source.clone(), false)
                .map_err(|error| Stop::Error(syntax_report(&error, &script, &source)))?
        } else {
            Code::plain(source)
        };
        let kind = match kind {
            Kind::Either if code.is_typescript_module() => Kind::Module,
            kind => kind,
        };
        let code = Rc::new(code);
        if let Some(error) = self.start(&code, &script, url.href(), kind)? {
            return Err(Self::not_compiled(&code, error, &script));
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
        let plain = Rc::new(Code::plain(code.to_string()));
        if let Some(error) = self.start(&plain, &script, &module, Kind::Either)? {
            let code = Rc::new(Self::typescript_instead(&plain, false, error, &script)?);
            let kind = if code.is_typescript_module() {
                Kind::Module
            } else {
                Kind::Either
            };
            if let Some(error) = self.start(&code, &script, &module, kind)? {
                return Err(Self::not_compiled(&code, error, &script));
            }
        }
        self.run_event_loop()
    }

    /// Runs a script given on the command line like [`Self::run_code`], then prints the value
    /// of its last expression as `console.log` would.
    ///
    /// # Errors
    ///
    /// * The run ends early (see [`Stop`]).
    pub fn print_code(&mut self, code: &str) -> Result<(), Stop> {
        let (script, _) = self.code_names();
        let now = self.state.system.elapsed();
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
            let mut text = console::format(rt, state, &[value.value()])?;
            text.push('\n');
            state.write(Stream::Out, text.as_bytes())?;
            Ok(())
        })?;
        self.run_event_loop()
    }

    /// Evaluates a script. The inner error says why it is none.
    fn eval(&mut self, code: &Rc<Code>, name: &str) -> Result<Result<Value, SyntaxError>, Stop> {
        *self.state.compiling.borrow_mut() = (name.to_string(), Rc::clone(code));
        self.guarded(|rt, _| match rt.eval_script(code.javascript(), name) {
            Err(JsError::Syntax(error)) => Ok(Err(error)),
            result => result.map(Ok),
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
        let module = resolve::path_to_url(&self.state.directory.join("[eval]"));
        (
            "[eval]".to_string(),
            module.map_or_else(|| "[eval]".to_string(), |url| url.href().to_string()),
        )
    }

    /// What the nearest `package.json` says a `.js` file is.
    fn package_kind(&mut self, file: &Path) -> Result<Kind, Stop> {
        for directory in file.ancestors().skip(1) {
            let package = directory.join("package.json");
            let Ok(text) = self.state.system.read(&package) else {
                continue;
            };
            let kind = self.guarded(|rt, state| {
                let value = state.parse_json(rt, &text)?;
                let key = rt.key("type");
                Ok(process::string_property(rt, &value, key))
            });
            return match kind {
                Ok(kind) => Ok(match kind.as_deref() {
                    Some("module") => Kind::Module,
                    Some("commonjs") => Kind::Script,
                    _ => Kind::Either,
                }),
                Err(Stop::Error(error)) => Err(Stop::Error(format!(
                    "Cannot read '{}': {error}",
                    package.display()
                ))),
                Err(stop) => Err(stop),
            };
        }
        Ok(Kind::Either)
    }

    /// Evaluates the main program and what it queued, unless it does not compile: then the error
    /// is that of the parse that got further.
    fn start(
        &mut self,
        code: &Rc<Code>,
        script: &str,
        module: &str,
        kind: Kind,
    ) -> Result<Option<SyntaxError>, Stop> {
        // Loading is not part of what the program's timers wait for.
        let now = self.state.system.elapsed();
        self.state.timers.borrow_mut().begin_round(now);
        let mut script_error = None;
        if kind != Kind::Module {
            script_error = self.eval(code, script)?.err();
            if script_error.is_none() {
                self.checkpoint()?;
                return Ok(None);
            }
            if kind == Kind::Script {
                return Ok(script_error);
            }
        }
        *self.state.main.borrow_mut() = module.to_string();
        *self.state.compiling.borrow_mut() = (module.to_string(), Rc::clone(code));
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

    /// Runs `f` as one turn: under the time limits, with what ended it early as a [`Stop`].
    pub(crate) fn guarded<T>(
        &mut self,
        f: impl FnOnce(&mut Runtime, &State) -> Result<T, JsError>,
    ) -> Result<T, Stop> {
        let turn = self.limits.turn_time.map(|t| Instant::now() + t);
        let deadline = match (turn, self.deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.turn = turn;
        self.rt.set_deadline(deadline);
        let result = f(&mut self.rt, &self.state);
        self.rt.set_deadline(None);
        if let Some(code) = self.state.exit.get() {
            return Err(Stop::Exit(code));
        }
        result.map_err(|error| self.stop(error))
    }

    fn stop(&mut self, error: JsError) -> Stop {
        match error {
            JsError::Thrown { value, .. } => {
                let stop = self.uncaught(value, "Uncaught");
                let (message, report) = self.state.unreadable.take();
                match &stop {
                    Stop::Error(text) if *text == format!("Uncaught [TypeError: {message}]") => {
                        Stop::Error(report)
                    }
                    _ => stop,
                }
            }
            JsError::Syntax(error) => {
                let (name, code) = self.state.compiling.borrow().clone();
                Self::not_compiled(&code, error, &resolve::shown(&name))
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
                    Some(fatal) => self.uncaught(fatal.value(), "Uncaught"),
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

    /// The report of an exception nothing caught.
    pub(crate) fn uncaught(&mut self, value: Value, label: &str) -> Stop {
        let value = self.rt.root_table().root(value);
        self.rt.set_deadline(Some(Instant::now() + REPORT_TIME));
        let text = self
            .state
            .inspect(&mut self.rt, &value.value(), &InspectOptions::default())
            .unwrap_or_else(|_| "an exception that cannot be shown".to_string());
        self.rt.set_deadline(None);
        Stop::Error(format!("{label} {text}"))
    }

    /// Runs what `process.nextTick` queued and microtasks until none is left, then looks for
    /// errors nothing handled.
    fn checkpoint(&mut self) -> Result<(), Stop> {
        self.drain()?;
        self.unhandled().into_iter().next().map_or(Ok(()), Err)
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
                self.invoke(&tick)?;
                // Each may queue the next, too short for the engine to look.
                self.turn = turn;
                if let Some(stop) = self.out_of_time() {
                    return Err(stop);
                }
                if interrupt.swap(false, Ordering::Relaxed) {
                    return Err(Stop::Interrupted);
                }
            }
            self.guarded(|rt, _| rt.run_jobs())?;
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
        let mut errors: Vec<(Rooted, &str)> = Vec::new();
        for error in self.rt.take_job_errors() {
            errors.push((roots.root(error), "Uncaught"));
        }
        let main = self.main.as_ref().map(Rooted::value);
        let main = main.and_then(|main| self.rt.promise_state_of(&main));
        if let Some(SettledState::Rejected(reason)) = main {
            errors.push((roots.root(reason), "Uncaught"));
        }
        // A promise is tracked when it is rejected, and again when a handler comes after all.
        let mut unhandled = Vec::new();
        for rejection in self.rt.take_rejections() {
            let promise = rejection.promise.as_object();
            if rejection.handled {
                unhandled.retain(|(p, _)| *p != promise);
            } else {
                unhandled.push((promise, roots.root(rejection.reason)));
            }
        }
        for (_, reason) in unhandled {
            errors.push((reason, "Uncaught (in promise)"));
        }
        errors
            .into_iter()
            .map(|(error, label)| self.uncaught(error.value(), label))
            .collect()
    }

    fn call(&mut self, callback: &Callback) -> Result<(), Stop> {
        self.invoke(callback)?;
        self.checkpoint()
    }

    fn invoke(&mut self, callback: &Callback) -> Result<(), Stop> {
        let args: Vec<Value> = callback.args.iter().map(Rooted::value).collect();
        self.guarded(|rt, _| rt.call_function(&callback.function.value(), &Value::Undefined, &args))
            .map(|_| ())
    }

    /// Runs the timers that are due and the immediates set before them: one round.
    pub(crate) fn run_round(&mut self) -> Result<(), Stop> {
        let now = self.state.system.elapsed();
        let mark = {
            let mut timers = self.state.timers.borrow_mut();
            timers.begin_round(now);
            timers.mark()
        };
        loop {
            let due = self.state.timers.borrow_mut().take_due(mark);
            let Some((callback, repeat)) = due else {
                break;
            };
            let result = self.call(&callback);
            // One that had to be stopped does not come back.
            if let Some(repeat) = repeat
                && matches!(result, Ok(()) | Err(Stop::Error(_)))
            {
                self.state.timers.borrow_mut().finish(repeat);
            }
            result?;
        }
        let last = self.state.timers.borrow().last_id();
        loop {
            let next = self.state.timers.borrow_mut().take_immediate(last);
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
        loop {
            self.run_round()?;
            if self.state.timers.borrow().has_immediates() {
                continue;
            }
            let Some(due) = self.state.timers.borrow().next_due() else {
                break;
            };
            self.wait(due.saturating_sub(self.state.system.elapsed()))?;
        }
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

    /// Until the next immediate or timer is due; `None` when there is none.
    pub(crate) fn next_round(&self) -> Option<Duration> {
        let due = self.state.timers.borrow().next_any()?;
        Some(due.saturating_sub(self.state.system.elapsed()))
    }

    /// Waits, but not past the end of the run.
    pub(crate) fn wait(&self, duration: Duration) -> Result<(), Stop> {
        let left = self
            .deadline
            .map(|d| d.saturating_duration_since(Instant::now()));
        match left {
            Some(left) if left < duration => {
                self.state.system.sleep(left);
                Err(self.run_time_over())
            }
            _ => {
                self.state.system.sleep(duration);
                Ok(())
            }
        }
    }

    /// Ends the program: reports what stopped it on standard error and returns its exit code.
    ///
    /// The code is `process.exitCode` (0 by default) at the end of the event loop, what
    /// `process.exit` was called with, 1 for uncaught errors, unhandled rejections and the
    /// memory bound, 13 for a main module that waits for nothing (as Node), and 124 for a time
    /// limit (as `timeout`).
    pub fn finish(&mut self, result: Result<(), Stop>) -> u8 {
        let (code, report) = match result {
            Ok(()) => {
                let process = self.process.clone();
                let code = self.guarded(|rt, _| Ok(process::chosen_exit_code(rt, &process)?));
                match code {
                    Ok(code) => return code,
                    Err(Stop::Error(report)) => (1, report),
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
        let _ = self
            .state
            .system
            .write(Stream::Err, format!("{report}\n").as_bytes());
        code
    }
}

/// The end of a run or turn that took longer than `limit`.
fn over(what: &str, limit: Option<Duration>) -> Stop {
    let limit = limit.unwrap_or_default().as_secs_f64();
    Stop::Time(format!("{what} longer than its limit ({limit} s)"))
}

/// The line of an error, and its column in UTF-16 units.
fn position(error: &SyntaxError, source: &str) -> (usize, usize) {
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

/// `file:line:column`, the source line with a caret under the error, and the message.
fn syntax_report(error: &SyntaxError, name: &str, source: &str) -> String {
    /// Characters of a long line shown on each side of the error.
    const AROUND: usize = 60;
    let mut offset = (error.offset as usize).min(source.len());
    while !source.is_char_boundary(offset) {
        offset -= 1;
    }
    let (line, column) = position(error, source);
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
    let kind = if error.too_deep {
        "RangeError"
    } else {
        "SyntaxError"
    };
    format!(
        "{}:{line}:{column}\n{before}{after}\n{caret}^\nUncaught {kind}: {}",
        escape_controls(name, false),
        escape_controls(&error.message, false)
    )
}

/// Runs the prelude and keeps what the host needs of the built-ins.
fn install_prelude(rt: &mut Runtime, state: &Rc<State>) {
    let roots = rt.root_table();
    let setup = |rt: &mut Runtime| -> Result<(), JsError> {
        let parse = rt.eval_script("JSON.parse", PRELUDE_NAME)?;
        *state.json_parse.borrow_mut() = Some(roots.root(parse));
        let prelude = roots.root(rt.eval_script(PRELUDE, PRELUDE_NAME)?);
        let natives = rt.new_object();
        let held = roots.root(Value::Object(natives));
        crate::data::install(rt, natives);
        define_next_tick(rt, state, natives);
        define_now(rt, state, natives);
        let timers = Rc::clone(state);
        rt.define_function(natives, "setBackgroundTimer", 2, move |rt, _, args| {
            let callback = callback(rt, args, 2)?;
            let ms = rt.to_number(&args.get(1).cloned().unwrap_or_default())?;
            let id = timers
                .timers
                .borrow_mut()
                .set_background(callback, delay(ms));
            Ok(Value::from(id))
        });
        let global = Value::Object(rt.global_object());
        let show =
            rt.call_function(&prelude.value(), &Value::Undefined, &[held.value(), global])?;
        *state.show.borrow_mut() = Some(roots.root(show));
        Ok(())
    };
    // Only a heap bound too small for the globals themselves stops it, and that stops the
    // script next.
    let ready = setup(rt);
    debug_assert!(
        matches!(ready, Ok(()) | Err(JsError::Terminated(_))),
        "{ready:?}"
    );
}

/// Defines `performance.now` on `object`.
fn define_now(rt: &mut Runtime, state: &Rc<State>, object: Gc) {
    let clock = Rc::clone(state);
    rt.define_function(object, "now", 0, move |_, _, _| {
        Ok(Value::Number(clock.system.elapsed().as_secs_f64() * 1000.0))
    });
}

/// Defines `nextTick` on `object`: the function runs before any microtask that is queued.
fn define_next_tick(rt: &mut Runtime, state: &Rc<State>, object: Gc) {
    let state = Rc::clone(state);
    rt.define_function(object, "nextTick", 1, move |rt, _, args| {
        let callback = callback(rt, args, 1)?;
        state.ticks.borrow_mut().push_back(callback);
        Ok(Value::Undefined)
    });
}

/// The function argument of a scheduling global.
fn callback(rt: &mut Runtime, args: &[Value], from: usize) -> JsResult<Callback> {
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
        args: args
            .iter()
            .skip(from)
            .map(|a| roots.root(a.clone()))
            .collect(),
    })
}

/// Defines the timer functions, `queueMicrotask` and `performance`.
fn install_timers(rt: &mut Runtime, state: &Rc<State>) {
    let global = rt.global_object();
    for (name, repeat) in [("setTimeout", false), ("setInterval", true)] {
        let state = Rc::clone(state);
        rt.define_function(global, name, 2, move |rt, _, args| {
            let callback = callback(rt, args, 2)?;
            let ms = match args.get(1) {
                Some(ms) => rt.to_number(ms)?,
                None => 0.0,
            };
            let id = state.timers.borrow_mut().set(callback, delay(ms), repeat);
            Ok(Value::from(id))
        });
    }
    let immediate = Rc::clone(state);
    rt.define_function(global, "setImmediate", 1, move |rt, _, args| {
        let callback = callback(rt, args, 1)?;
        let id = immediate.timers.borrow_mut().set_immediate(callback);
        Ok(Value::from(id))
    });
    for name in ["clearTimeout", "clearInterval", "clearImmediate"] {
        let state = Rc::clone(state);
        rt.define_function(global, name, 1, move |rt, _, args| {
            if let Some(id @ (Value::Number(_) | Value::String(_))) = args.first() {
                let id = rt.to_uint32(id)?;
                state.timers.borrow_mut().clear(id);
            }
            Ok(Value::Undefined)
        });
    }
    // Runs a microtask, whose exception ends the program before any later one runs.
    let fatal = Rc::clone(state);
    let run = rt.create_function("", 1, move |rt, _, args| {
        let function = args.first().cloned().unwrap_or_default();
        match rt.call(&function, &Value::Undefined, &[]) {
            Ok(_) => Ok(Value::Undefined),
            Err(Throw::Value(error)) => {
                *fatal.fatal.borrow_mut() = Some(rt.root_table().root(error));
                Err(Throw::Terminate(Termination::Interrupted))
            }
            Err(stop) => Err(stop),
        }
    });
    let run = rt.root_table().root(run);
    rt.define_function(global, "queueMicrotask", 1, move |rt, _, args| {
        let callback = callback(rt, args, 1)?;
        rt.enqueue_callback(run.value(), vec![callback.function.value()]);
        Ok(Value::Undefined)
    });
    let performance = rt.new_object();
    define_now(rt, state, performance);
    let running = state.system.elapsed().as_secs_f64() * 1000.0;
    let origin = state.system.wall_ms() - running;
    let key = rt.key("timeOrigin");
    // A plain new property of a plain object: it cannot fail.
    let _ = rt.create_data_property(performance, key, Value::Number(origin));
    rt.set_global("performance", Value::Object(performance));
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
