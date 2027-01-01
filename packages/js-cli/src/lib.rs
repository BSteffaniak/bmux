#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The command line of `bmux js`: runs JavaScript and TypeScript files and code on `bmux_js`.

mod args;
mod editor;
mod history;
mod install;
mod installed;
#[cfg(feature = "interrupt")]
mod interrupt;
mod job;
mod manager;
mod node;
mod prompt;
mod run_script;
mod second_name;
mod settings;
mod workspaces;

use std::ffi::OsString;
use std::io::{IsTerminal as _, Read as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use args::{Cli, Program};
use bmux_cli_output::printable;
use bmux_config_composition::{AppDirs, Platform};
use bmux_js_host::{
    Access, COVERAGE_VARIABLE, Channel, Host, HostOptions, Limits, NativeSystem, Preload, Runner,
    Stop, coverage_directory, inherited_test_options, inherited_watch, inherited_watch_file,
    is_coverage_variable, on_script_thread, usual_path,
};
use manager::Manager;
use settings::Around;

/// Exit code for wrong arguments.
const USAGE: u8 = 2;

/// The version of Node that scripts see (`process.version`).
const NODE_VERSION: &str = "v24.18.0";

/// The first argument of a program that was started by the name `node`: what follows are the
/// arguments of Node.
pub const AS_NODE: &str = "--as-node";

/// The number of `SIGINT`.
pub const INTERRUPT: i32 = 2;

pub use bmux_js_host::{Ports, Signals};
pub use prompt::end_prompt;
pub use settings::{InstallSettings, Settings, wrong as wrong_settings};

/// Runs with a full argument list, the program's name first; returns the exit code. Everything
/// there is to say was printed.
#[cfg(feature = "interrupt")]
#[must_use]
pub fn run_from(arguments: impl IntoIterator<Item = OsString>) -> u8 {
    let mut arguments: Vec<OsString> = arguments.into_iter().collect();
    let option = arguments
        .first()
        .and_then(|name| second_name::option_of(name));
    if let Some(option) = option {
        arguments.insert(1, option.into());
    }
    run_with(arguments, &Settings::default(), interrupt::watch)
}

/// [`run_from`] for a process that listens for Ctrl-C itself.
///
/// `watch` is called when a prompt opens or an install starts. From then on it has to set the flag
/// each time Ctrl-C is pressed, and to end the process at `SIGTERM` and `SIGHUP` with
/// [`end_prompt`]; but not when [`Signals::takes`] says that the signal is seen to
/// ([`INTERRUPT`] is Ctrl-C's). `settings` are the person's.
#[must_use]
pub fn run_with(
    arguments: impl IntoIterator<Item = OsString>,
    settings: &Settings,
    watch: impl FnOnce(Arc<AtomicBool>, Signals) + Send,
) -> u8 {
    let mut arguments: Vec<OsString> = arguments.into_iter().collect();
    if arguments.get(1).is_some_and(|word| word == "install") {
        arguments.remove(1);
        return install::run(arguments, settings, &directory(), watch);
    }
    let around = Around {
        home: std::env::home_dir().filter(|home| home.is_absolute()),
        directory: directory(),
    };
    if arguments.get(1).is_some_and(|word| word == AS_NODE) {
        arguments.drain(..2);
        return as_node(&arguments, settings, &around, watch);
    }
    if let Some(manager) = arguments.get(1).and_then(|word| Manager::of_option(word)) {
        return manager.run(&arguments[2..], settings, &around, watch);
    }
    let mut cli = match Cli::parse(arguments.iter().cloned()) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return error.exit_code();
        }
    };
    let options: Vec<String> = cli.options(&arguments).into_iter().map(lossy).collect();
    let mut input = None;
    let mut package_script = None;
    if Cli::is_run(&arguments) && cli.eval.is_none() && cli.print.is_none() {
        match run_script::instead_of_file(&cli, &options, settings, &around) {
            run_script::Instead::Done(code) => return code,
            run_script::Instead::File => {}
            run_script::Instead::Input(code) => input = Some(code),
            run_script::Instead::Watch(watch) => package_script = Some(watch),
        }
    }
    if let Some(script) = package_script {
        // As below: what watches a script needs no restriction.
        let start = Start {
            program: &Program::Watch(script),
            input: None,
            options: Vec::new(),
            features: node::Features::default(),
            limits: Limits::default(),
            access: Access::Open,
            data: settings.data.clone(),
            node: None,
            conditions: Vec::new(),
        };
        return on_script_thread(|| run(start, watch));
    }
    if let Some(option) = cli.of_scripts() {
        eprintln!("error: {option} needs a script of package.json: `run NAME`");
        return USAGE;
    }
    let features = node::Features {
        source_maps: cli.enable_source_maps,
        ..node::Features::default()
    };
    let watch_wanted = cli.watching(&options);
    let conditions = std::mem::take(&mut cli.conditions);
    let outer = restrictions_from_outside().and_then(|access| cli.restrict(access));
    let access = outer.and_then(|()| cli.access(settings, &around));
    let parts = access.and_then(|access| Ok((cli.program()?, access)));
    let parts = parts.and_then(|((program, limits), access)| {
        // What is watched reads the same options, and is restricted by them. What watches it runs
        // no script.
        Ok(match watch_wanted? {
            Some(watch) => ((program.watched(watch)?, Limits::default()), Access::Open),
            None => ((program, limits), access),
        })
    });
    let ((program, limits), access) = match parts {
        Ok(parts) => parts,
        Err(message) => {
            eprintln!("error: {message}");
            return USAGE;
        }
    };
    let is_terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let program = match program {
        Program::Inputs if !is_terminal => Program::Stdin {
            print: false,
            arguments: Vec::new(),
        },
        program => program,
    };
    let start = Start {
        program: &program,
        input,
        options,
        features,
        limits,
        access,
        data: settings.data.clone(),
        node: None,
        conditions,
    };
    on_script_thread(|| run(start, watch))
}

/// What `node` does with these `arguments`.
fn as_node(
    arguments: &[OsString],
    settings: &Settings,
    around: &Around,
    watch: impl FnOnce(Arc<AtomicBool>, Signals) + Send,
) -> u8 {
    let failed = |why: &str| {
        eprintln!("node: {}", printable(why));
        node::USAGE
    };
    let variable = std::env::var_os("NODE_OPTIONS").map(lossy);
    let call = match node::parse(arguments, variable.as_deref()) {
        Ok(call) => call,
        Err(why) => {
            // Those are for the installed Node, which may know more.
            if installed::is_installing()
                && let Some(code) = installed::run_instead(arguments, settings, around)
            {
                return code;
            }
            return failed(&why);
        }
    };
    let program = match call.what {
        node::What::Version => {
            println!("{NODE_VERSION}");
            return 0;
        }
        node::What::Help => {
            print!("{}", node::HELP);
            return 0;
        }
        node::What::Run(program) => program,
    };
    let file = match &program {
        Program::File { path, .. } => Some(around.directory.join(path)),
        _ => None,
    };
    let is_restricted = !call.access.is_empty();
    if !is_restricted
        && (installed::is_installing()
            || file.is_some_and(|file| installed::is_manager(&file, around)))
        && let Some(code) = installed::run_instead(arguments, settings, around)
    {
        return code;
    }
    let access = std::iter::once(OsString::from("node")).chain(call.access);
    let access = Cli::parse(access)
        .map_err(|error| error.to_string())
        .and_then(|mut cli| {
            cli.restrict(restrictions_from_outside()?)?;
            cli.access(settings, around)
        });
    let access = match access {
        Ok(access) => access,
        Err(why) => return failed(&why),
    };
    let mut limits = Limits::default();
    let wanted = (call.heap_mb as usize).saturating_mul(1 << 20);
    limits.heap_bytes = limits.heap_bytes.map(|bytes| bytes.max(wanted));
    let is_terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let program = match program {
        Program::Inputs if !is_terminal => Program::Stdin {
            print: false,
            arguments: Vec::new(),
        },
        program => program,
    };
    let start = Start {
        program: &program,
        input: None,
        options: call.options,
        features: call.features,
        limits,
        access,
        data: data_directory(settings),
        node: Some(AsNode {
            preload: call.preload,
            flags: call.flags,
            tests: call.tests,
        }),
        conditions: call.conditions,
    };
    on_script_thread(|| run(start, watch))
}

/// The options by which the program that started this one restricts it.
fn restrictions_from_outside() -> Result<Vec<OsString>, String> {
    let variable = |name| std::env::var_os(name).map(lossy);
    let (options, more) = (variable("NODE_OPTIONS"), variable("BMUX_JS_OPTIONS"));
    node::restrictions(options.as_deref(), more.as_deref())
}

/// The directory of `bmux`'s data, if it is known.
fn data_directory(settings: &Settings) -> Option<PathBuf> {
    settings.data.clone().or_else(|| {
        let environment = std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        let directories = AppDirs::resolve("bmux", &environment, Platform::current());
        directories.ok().map(|directories| directories.data)
    })
}

/// What scripts start to run others: `process.execPath`, a link in the `data` directory. For `node`
/// it is that name again, as the options that scripts pass on are Node's.
fn runner(data: PathBuf, is_node: bool) -> Runner {
    Runner::new("js", move || {
        let link = if is_node {
            second_name::find_node(&data).ok().flatten()
        } else {
            second_name::find(&data)
        };
        link.map(|path| lossy(usual_path(path).into_os_string()))
    })
}

fn directory() -> PathBuf {
    std::env::current_dir().map_or_else(|_| PathBuf::from("/"), usual_path)
}

/// What to run, and how.
struct Start<'a> {
    program: &'a Program,
    /// What standard input held, if it was read already.
    input: Option<String>,
    /// The options that said so.
    options: Vec<String>,
    features: node::Features,
    limits: Limits,
    access: Access,
    /// The directory for links to this program, if scripts start it by one.
    data: Option<PathBuf>,
    /// This program is called `node`.
    node: Option<AsNode>,
    /// Conditions that hold in the `exports` of packages besides the usual ones.
    conditions: Vec<String>,
}

#[derive(Default)]
struct AsNode {
    preload: Vec<Preload>,
    flags: Vec<&'static str>,
    /// Options for tests: names and values in turn.
    tests: Vec<String>,
}

fn run(start: Start<'_>, watch: impl FnOnce(Arc<AtomicBool>, Signals)) -> u8 {
    let Start {
        program,
        input,
        options,
        features,
        limits,
        access,
        data,
        node,
        conditions,
    } = start;
    let mut env: Vec<_> = std::env::vars_os()
        .map(|(name, value)| (lossy(name), lossy(value)))
        .collect();
    let channel = Channel::inherited(&mut env).unwrap_or_else(|why| {
        eprintln!("bmux js: {why}");
        None
    });
    let mut tests = inherited_test_options(&mut env);
    let watched_by = inherited_watch(&mut env).filter(|_| channel.is_some());
    let system = Rc::new(NativeSystem::new());
    let directory = directory();
    // The runner counts by the same files, which go away after it if nobody asked for them.
    let is_wanted = |node: &AsNode| node.tests.iter().any(|name| name == TEST_COVERAGE);
    let reads_coverage = node.as_ref().is_some_and(is_wanted);
    let own_coverage = reads_coverage.then(|| OwnCoverage::new(&mut env)).flatten();
    let coverage = coverage_directory(&mut env, &directory);
    let options = HostOptions {
        argv: script_arguments(program),
        runner: data.map(|data| runner(data, node.is_some())),
        exec_argv: options,
        env,
        directory,
        limits,
        access,
        vm_modules: features.vm_modules,
        source_maps: features.source_maps,
        conditions,
        reads_node_options: node.is_some(),
        coverage,
        gc_interval: gc_interval(),
    };
    let mut host = Host::new(system, &options);
    if let Some(channel) = channel {
        host.connect(channel);
    }
    if let Some(word) = watched_by {
        host.tell_files(word);
    } else if let Some(file) = inherited_watch_file(&options.env) {
        host.tell_files_in(Appended(file));
    }
    let is_node = node.is_some();
    let node = node.unwrap_or_default();
    tests.extend(node.tests);
    host.set_test_options(tests);
    for flag in node.flags {
        host.set_process_flag(flag);
    }
    if matches!(program, Program::Inputs) {
        host.open_prompt();
    }
    let result = host.check_coverage(reads_coverage);
    let result = result.map_err(|stop| own_coverage.as_ref().map_or(stop, OwnCoverage::refused));
    let result = result.and_then(|()| host.preload(&node.preload));
    let result = result.and_then(|()| match program {
        // Node looks further than for this file.
        Program::File { path, .. } if is_node && !is_file(Path::new(path)) => {
            let path = host.program_of(Path::new(path))?;
            host.run_file(&path)
        }
        Program::File { path, .. } => host.run_file(Path::new(path)),
        Program::Code {
            code, print: false, ..
        } => host.run_code(code),
        Program::Code { code, .. } => host.print_code(code),
        Program::Stdin { print, .. } => {
            let code = input
                .map_or_else(read_input, Ok)
                .map_err(|error| Stop::Error(format!("Cannot read standard input: {error}")))?;
            if *print {
                host.print_code(&code)
            } else {
                host.run_code(&code)
            }
        }
        Program::Tests(patterns) => {
            let patterns: Vec<_> = patterns.iter().cloned().map(lossy).collect();
            host.run_tests(&patterns)
        }
        Program::Watch(what) => host.watch(what),
        Program::Inputs => {
            watch(host.interrupt_handle(), host.signals(end_prompt));
            prompt::run(&mut host, &options.env)
        }
    });
    let code = host.finish(result);
    drop(own_coverage);
    // The process ends next, which gives the heap back faster than freeing it does.
    std::mem::forget(host);
    code
}

/// The option for a table of what ran.
const TEST_COVERAGE: &str = "--experimental-test-coverage";

/// A directory for the files of the coverage, as long as this is there.
struct OwnCoverage(PathBuf);

impl OwnCoverage {
    /// Makes it known in `env`, unless another one is.
    fn new(env: &mut Vec<(String, String)>) -> Option<Self> {
        if coverage_directory(&mut env.clone(), Path::new("")).is_some() {
            return None;
        }
        env.retain(|(name, _)| !is_coverage_variable(name));
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let time = time.map_or(0, |time| time.as_nanos());
        let name = format!("bmux-js-coverage-{}-{time}", std::process::id());
        let own = usual_path(std::env::temp_dir()).join(name);
        #[cfg_attr(windows, allow(unused_mut))] // Only Unix has something to set.
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        if let Err(error) = builder.create(&own) {
            eprintln!("bmux js: no directory for the coverage: {error}");
            return None;
        }
        env.push((COVERAGE_VARIABLE.to_string(), lossy(own.clone().into())));
        Some(Self(own))
    }

    /// What a run is told that may not use it.
    fn refused(&self) -> Stop {
        let above = self.0.parent().unwrap_or(&self.0).display();
        Stop::Error(format!(
            "{TEST_COVERAGE}: this restricted run may not keep the counts in a directory in \
             '{above}'. Name another one with {COVERAGE_VARIABLE}=DIRECTORY, and allow it with \
             --allow-fs-read=DIRECTORY and --allow-fs-write=DIRECTORY"
        ))
    }
}

impl Drop for OwnCoverage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A file that is only open while something is added: macOS tells of a change when it is closed.
struct Appended(PathBuf);

impl std::io::Write for Appended {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut file = std::fs::OpenOptions::new().append(true).open(&self.0)?;
        file.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn read_input() -> std::io::Result<String> {
    let mut code = String::new();
    std::io::stdin().read_to_string(&mut code)?;
    Ok(code)
}

/// Whether there is something that can be read as a file: also a pipe.
fn is_file(path: &Path) -> bool {
    path.exists() && !path.is_dir()
}

/// `BMUX_JS_GC_STRESS=BYTES` collects that often, in builds for tests only.
fn gc_interval() -> Option<usize> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var("BMUX_JS_GC_STRESS").ok()?.parse().ok()
}

/// `process.argv`: this program, the script's absolute path if there is one, its arguments.
fn script_arguments(program: &Program) -> Vec<String> {
    let executable = std::env::current_exe().map_or_else(|_| PathBuf::from("bmux"), usual_path);
    let mut argv = vec![lossy(executable.into_os_string())];
    let arguments = match program {
        Program::File { path, arguments } => {
            let path = std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path));
            argv.push(lossy(path.into_os_string()));
            arguments
        }
        Program::Code { arguments, .. } | Program::Stdin { arguments, .. } => arguments,
        Program::Tests(patterns) => patterns,
        Program::Inputs | Program::Watch(_) => return argv,
    };
    argv.extend(arguments.iter().cloned().map(lossy));
    argv
}

fn lossy(text: OsString) -> String {
    text.into_string()
        .unwrap_or_else(|text| text.to_string_lossy().into_owned())
}
