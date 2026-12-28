//! `bmuxjs`: a second name of this program, under which it runs scripts as `node` does.
//!
//! `bmux js` makes a link with that name and gives it to scripts as `process.execPath`, which
//! they start with a script and its arguments. The link is in bmux's own data directory, so
//! nobody types that name.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The command that runs scripts.
const COMMAND: &str = "js";

/// Whether `program`, the first argument of a process, is that name.
fn is_name(program: &OsStr) -> bool {
    // As `bmux_js_cli` names the link.
    let name = if cfg!(windows) {
        "bmuxjs.exe"
    } else {
        "bmuxjs"
    };
    Path::new(program).file_name() == Some(OsStr::new(name))
}

/// Whether this process was started by that name.
pub fn is_used() -> bool {
    switchy_env::args_os()
        .next()
        .is_some_and(|name| is_name(&name))
}

/// The arguments of this process: `bmux js ...` for `bmuxjs ...`.
pub(super) fn arguments() -> Vec<OsString> {
    with_command(switchy_env::args_os())
}

fn with_command(arguments: impl Iterator<Item = OsString>) -> Vec<OsString> {
    let mut arguments: Vec<_> = arguments.collect();
    if arguments.first().is_some_and(|name| is_name(name)) {
        arguments.insert(1, COMMAND.into());
    }
    arguments
}

/// This program's file, next to which its plugins are: not the link, which macOS tells.
pub(super) fn executable() -> std::io::Result<PathBuf> {
    let executable = switchy_env::current_exe()?;
    if is_used() {
        return switchy_fs::sync::canonicalize(executable);
    }
    Ok(executable)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given(arguments: &[&str]) -> Vec<String> {
        let arguments = with_command(arguments.iter().map(OsString::from));
        arguments
            .into_iter()
            .map(|text| text.into_string().unwrap())
            .collect()
    }

    #[test]
    fn only_that_name_runs_scripts() {
        let name = if cfg!(windows) {
            "bmuxjs.exe"
        } else {
            "bmuxjs"
        };
        let path = format!("/some/where/{name}");
        assert_eq!(given(&[&path, "a.js", "b"]), [&path, "js", "a.js", "b"]);
        assert_eq!(given(&[name]), [name, "js"]);
        // What is a mode of bmux elsewhere is a file here.
        assert_eq!(given(&[name, "bench"]), [name, "js", "bench"]);
        for other in [
            "bmux",
            "bmux-js",
            "bmux-dev",
            "bmuxjs2",
            "/bmuxjs/bmux",
            "node",
            "",
        ] {
            assert_eq!(given(&[other, "a.js"]), [other, "a.js"], "{other}");
        }
        assert_eq!(given(&[]), [""; 0]);
    }
}
