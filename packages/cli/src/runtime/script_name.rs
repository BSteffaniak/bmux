//! Other names of this program, under which it runs scripts.
//!
//! - `bmuxjs`: `bmux js` makes a link with that name and gives it to scripts as
//!   `process.execPath`, which they start with a script and its arguments.
//! - `node`: `bmux js run NAME` puts a link with that name first in the `PATH` of scripts of a
//!   `package.json`. By that name, the arguments are those of Node.
//! - `npm`, `npx`, `yarn` and `pnpm`: these are last in that `PATH`, for computers without them.
//!
//! The links are in bmux's own data directory, so nobody types these names.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The command that runs scripts.
const COMMAND: &str = "js";

/// The links, as `bmux_js_cli` names them, and what each stands for.
const LINKS: [(&str, &[&str]); 6] = [
    ("bmuxjs", &[COMMAND]),
    ("node", &[COMMAND, "--as-node"]),
    ("npm", &[COMMAND, "--as-npm"]),
    ("npx", &[COMMAND, "--as-npx"]),
    ("yarn", &[COMMAND, "--as-yarn"]),
    ("pnpm", &[COMMAND, "--as-pnpm"]),
];

/// What stands for `program`, the first argument of a process, if it is one of those names.
fn command_of(program: &OsStr) -> Option<&'static [&'static str]> {
    let name = Path::new(program).file_name()?;
    // A shell of Windows leaves the ending out.
    let is = |link: &str| {
        if cfg!(windows) {
            name.eq_ignore_ascii_case(link) || name.eq_ignore_ascii_case(format!("{link}.exe"))
        } else {
            name == link
        }
    };
    let link = LINKS.iter().find(|(link, _)| is(link));
    link.map(|(_, command)| *command)
}

/// Whether this process was started by such a name.
pub fn is_used() -> bool {
    switchy_env::args_os()
        .next()
        .is_some_and(|name| command_of(&name).is_some())
}

/// The arguments of this process: `bmux js ...` for `bmuxjs ...`.
pub(super) fn arguments() -> Vec<OsString> {
    with_command(switchy_env::args_os())
}

fn with_command(arguments: impl Iterator<Item = OsString>) -> Vec<OsString> {
    let mut arguments: Vec<_> = arguments.collect();
    if let Some(command) = arguments.first().and_then(|name| command_of(name)) {
        arguments.splice(1..1, command.iter().map(OsString::from));
    }
    arguments
}

/// This program's file, next to which its plugins are: not the link, which macOS tells.
pub(super) fn executable() -> std::io::Result<PathBuf> {
    let executable = switchy_env::current_exe()?;
    if !is_used() {
        return Ok(executable);
    }
    if cfg!(windows)
        && let Some(program) = linked_program(&executable)
    {
        return Ok(program);
    }
    switchy_fs::sync::canonicalize(executable)
}

/// Whose `link` it is: a hard link does not lead there, so `bmux_js_cli` wrote it into the file
/// `program` beside it, or above the directory that is for `node`.
fn linked_program(link: &Path) -> Option<PathBuf> {
    let near = link.ancestors().skip(1).take(2);
    let mut files = near.map(|directory| directory.join("program"));
    let program = files.find_map(|file| switchy_fs::sync::read_to_string(file).ok())?;
    Some(PathBuf::from(program)).filter(|program| switchy_fs::exists(program))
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
        // By the other one, all is Node's.
        let node = path.replace("bmuxjs", "node");
        assert_eq!(given(&[&node, "-v"]), [&node, "js", "--as-node", "-v"]);
        assert_eq!(given(&["node"]), ["node", "js", "--as-node"]);
        assert_eq!(given(&["npm", "t"]), ["npm", "js", "--as-npm", "t"]);
        for other in [
            "bmux",
            "bmux-js",
            "bmux-dev",
            "bmuxjs2",
            "/bmuxjs/bmux",
            "nodejs",
            "/node/bmux",
            "",
        ] {
            assert_eq!(given(&[other, "a.js"]), [other, "a.js"], "{other}");
        }
        assert_eq!(given(&[]), [""; 0]);
    }

    #[test]
    fn a_hard_link_says_whose_it_is() {
        let name = format!("bmux-script-name-{}", std::process::id());
        let root = bmux_test_tmp::root().join(name);
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let program = root.join("bmux.exe");
        std::fs::write(root.join("program"), program.to_str().unwrap()).unwrap();
        for link in ["bmuxjs.exe", "bin/node.exe"] {
            let _ = std::fs::remove_file(&program);
            assert_eq!(linked_program(&root.join(link)), None);
            std::fs::write(&program, "").unwrap();
            assert_eq!(linked_program(&root.join(link)), Some(program.clone()));
        }
        assert_eq!(linked_program(&root.join("a/b/node.exe")), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
