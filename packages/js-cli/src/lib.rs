#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The command line of `bmux js`: runs JavaScript and TypeScript files and code on `bmux_js`.

mod args;
mod editor;
mod history;
mod install;
#[cfg(feature = "interrupt")]
mod interrupt;
mod prompt;
mod second_name;
mod settings;

use std::ffi::OsString;
use std::io::{IsTerminal as _, Read as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use args::{Cli, Program};
use bmux_js_host::{
    Access, Channel, Host, HostOptions, Limits, NativeSystem, Runner, Stop, on_script_thread,
    usual_path,
};
use settings::Around;

/// Exit code for wrong arguments.
const USAGE: u8 = 2;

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
    let cli = match Cli::parse(arguments.iter().cloned()) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return error.exit_code();
        }
    };
    let options = cli.options(&arguments);
    let options = options.into_iter().map(lossy).collect();
    let around = Around {
        home: std::env::home_dir().filter(|home| home.is_absolute()),
        directory: directory(),
    };
    let access = cli.access(settings, &around);
    let parts = access.and_then(|access| Ok((cli.program()?, access)));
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
            arguments: Vec::new(),
        },
        program => program,
    };
    let data = settings.data.as_deref();
    let start = Start {
        program: &program,
        options,
        limits,
        access,
    };
    on_script_thread(|| run(start, data, watch))
}

fn directory() -> PathBuf {
    std::env::current_dir().map_or_else(|_| PathBuf::from("/"), usual_path)
}

/// What to run, and how.
struct Start<'a> {
    program: &'a Program,
    /// The options that said so.
    options: Vec<String>,
    limits: Limits,
    access: Access,
}

fn run(start: Start<'_>, data: Option<&Path>, watch: impl FnOnce(Arc<AtomicBool>, Signals)) -> u8 {
    let Start {
        program,
        options,
        limits,
        access,
    } = start;
    let mut env = std::env::vars_os()
        .map(|(name, value)| (lossy(name), lossy(value)))
        .collect();
    let channel = Channel::inherited(&mut env).unwrap_or_else(|why| {
        eprintln!("bmux js: {why}");
        None
    });
    let system = Rc::new(NativeSystem::new());
    let options = HostOptions {
        argv: script_arguments(program),
        runner: data.map(|data| {
            let data = data.to_path_buf();
            Runner::new("js", move || {
                second_name::find(&data).map(|path| lossy(usual_path(path).into_os_string()))
            })
        }),
        exec_argv: options,
        env,
        directory: directory(),
        limits,
        access,
        gc_interval: gc_interval(),
    };
    let mut host = Host::new(system, &options);
    if let Some(channel) = channel {
        host.connect(channel);
    }
    let result = match program {
        Program::File { path, .. } => host.run_file(Path::new(path)),
        Program::Code {
            code, print: false, ..
        } => host.run_code(code),
        Program::Code { code, .. } => host.print_code(code),
        Program::Stdin { .. } => {
            let mut code = String::new();
            match std::io::stdin().read_to_string(&mut code) {
                Ok(_) => host.run_code(&code),
                Err(error) => Err(Stop::Error(format!("Cannot read standard input: {error}"))),
            }
        }
        Program::Inputs => {
            watch(host.interrupt_handle(), host.signals(end_prompt));
            prompt::run(&mut host, &options.env)
        }
    };
    let code = host.finish(result);
    // The process ends next, which gives the heap back faster than freeing it does.
    std::mem::forget(host);
    code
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
        Program::Code { arguments, .. } | Program::Stdin { arguments } => arguments,
        Program::Inputs => return argv,
    };
    argv.extend(arguments.iter().cloned().map(lossy));
    argv
}

fn lossy(text: OsString) -> String {
    text.into_string()
        .unwrap_or_else(|text| text.to_string_lossy().into_owned())
}
