#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The command line of `bmux js`: runs JavaScript files and code on `bmux_js`.

mod args;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use args::{Cli, Program};
use bmux_js_host::{Host, HostOptions, Limits, NativeSystem, on_script_thread};

/// Exit code for wrong arguments.
const USAGE: u8 = 2;

/// Runs with a full argument list, the program's name first; returns the exit code. Everything
/// there is to say was printed.
#[must_use]
pub fn run_from(arguments: impl IntoIterator<Item = OsString>) -> u8 {
    let cli = match Cli::parse(arguments) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return error.exit_code();
        }
    };
    let (program, limits) = match cli.program() {
        Ok(parts) => parts,
        Err(message) => {
            eprintln!("error: {message}");
            return USAGE;
        }
    };
    on_script_thread(|| run(&program, limits))
}

fn run(program: &Program, limits: Limits) -> u8 {
    let system = Rc::new(NativeSystem::new());
    let directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let options = HostOptions {
        argv: script_arguments(program),
        env: std::env::vars_os()
            .map(|(name, value)| (lossy(name), lossy(value)))
            .collect(),
        directory,
        limits,
        gc_interval: gc_interval(),
    };
    let mut host = Host::new(system, &options);
    let result = match program {
        Program::File { path, .. } => host.run_file(Path::new(path)),
        Program::Code {
            code, print: false, ..
        } => host.run_code(code),
        Program::Code { code, .. } => host.print_code(code),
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
    let executable = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("bmux"));
    let mut argv = vec![lossy(executable.into_os_string())];
    let arguments = match program {
        Program::File { path, arguments } => {
            let path = std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path));
            argv.push(lossy(path.into_os_string()));
            arguments
        }
        Program::Code { arguments, .. } => arguments,
    };
    argv.extend(arguments.iter().cloned().map(lossy));
    argv
}

fn lossy(text: OsString) -> String {
    text.into_string()
        .unwrap_or_else(|text| text.to_string_lossy().into_owned())
}
