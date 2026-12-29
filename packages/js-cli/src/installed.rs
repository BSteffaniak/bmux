//! The installed Node, where this program's `node` would not do.
//!
//! npm and its like are programs for Node, and what they install has to be the same as with it. So
//! this `node` hands over to the installed one when it is asked to run one of them, or an install
//! script. The scripts that npm runs for a project still find this `node`, which stays first in
//! `PATH`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(not(unix))]
use bmux_js_install::Foreground;
use bmux_js_install::{Project, installed_node};

#[cfg(not(unix))]
use crate::run_script::{exit_code, relay};
use crate::second_name;
use crate::settings::{Around, Settings};

/// The packages of programs that install packages.
const MANAGERS: [&str; 5] = ["npm", "npx", "yarn", "pnpm", "corepack"];

/// What such a program runs while it installs.
const INSTALL_EVENTS: [&str; 8] = [
    "preinstall",
    "install",
    "postinstall",
    "prepublish",
    "preprepare",
    "prepare",
    "postprepare",
    "dependencies",
];

/// The installed Node: the first in `PATH` that is neither this program nor part of a project.
pub fn find(around: &Around) -> Option<PathBuf> {
    let directories = path_without_ours();
    let path = std::env::join_paths(directories).ok()?;
    installed_node(&path, project_directory(around).as_deref())
}

/// The directories of `PATH`, without those with other names of this program.
pub fn path_without_ours() -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|directory| !second_name::is_own_place(directory))
        .collect()
}

/// The directory of the nearest `package.json`, unless that has the person's home in it.
fn project_directory(around: &Around) -> Option<PathBuf> {
    let project = Project::nearest(&around.directory)?;
    let has_home = |home: &PathBuf| home.starts_with(&project);
    if around.home.as_ref().is_some_and(has_home) {
        return None;
    }
    project.canonicalize().ok()
}

/// Whether npm or the like started this process to run an install script.
pub fn is_installing() -> bool {
    let variable = |name: &str| std::env::var(name).unwrap_or_default();
    is_install_event(&variable("npm_command"), &variable("npm_lifecycle_event"))
}

fn is_install_event(command: &str, event: &str) -> bool {
    // A script that a person or another script runs can have such a name, too.
    !matches!(command, "" | "run" | "run-script") && INSTALL_EVENTS.contains(&event)
}

/// Whether `file` belongs to npm or the like. One that is part of the project is a script as any.
pub fn is_manager(file: &Path, around: &Around) -> bool {
    let Ok(file) = file.canonicalize() else {
        return false;
    };
    let of_project = |directory: &Path| file.starts_with(directory.join("node_modules"));
    if around.directory.ancestors().any(of_project)
        || project_directory(around).is_some_and(|project| file.starts_with(project))
    {
        return false;
    }
    file.ancestors().skip(1).any(|directory| {
        let name = Project::name_of(directory);
        name.is_some_and(|name| MANAGERS.contains(&name.as_str()))
    })
}

/// Runs the installed Node with `arguments`; none if there is none, or if this process may not
/// start programs.
pub fn run_instead(arguments: &[OsString], settings: &Settings, around: &Around) -> Option<u8> {
    if settings.restricted && !settings.allow_child_process {
        return None;
    }
    let node = find(around)?;
    let mut command = Command::new(&node);
    command.args(arguments);
    let failed = |error: std::io::Error| {
        eprintln!("node: cannot start {}: {error}", node.display());
        1
    };
    #[cfg(unix)]
    {
        // Nothing is left of this process that would have to wait.
        let error = std::os::unix::process::CommandExt::exec(&mut command);
        Some(failed(error))
    }
    #[cfg(not(unix))]
    {
        let foreground = Foreground::default();
        let signals = relay(&foreground, None);
        let exit = foreground.run(&mut command);
        Some(exit.map_or_else(failed, |exit| exit_code(exit, &signals)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_scripts_are_known_by_what_npm_says() {
        for (command, event, expected) in [
            ("ci", "postinstall", true),
            ("install", "install", true),
            ("exec", "preinstall", true),
            ("run", "postinstall", false),
            ("run-script", "prepare", false),
            ("", "install", false),
            ("ci", "build", false),
            ("exec", "npx", false),
        ] {
            assert_eq!(
                is_install_event(command, event),
                expected,
                "{command} {event}"
            );
        }
    }

    #[test]
    fn a_manager_is_one_only_outside_of_the_project() {
        let name = format!("bmux-js-managers-{}", std::process::id());
        let root = bmux_test_tmp::root().join(name);
        let write = |name: &str, text: &str| {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let npm = r#"{"name": "npm"}"#;
        write("lib/node_modules/npm/package.json", npm);
        write("lib/node_modules/npm/bin/npm-cli.js", "");
        write(
            "lib/node_modules/npm/node_modules/a/package.json",
            r#"{"name": "a"}"#,
        );
        write("lib/node_modules/npm/node_modules/a/a.js", "");
        write(
            "lib/node_modules/other/package.json",
            r#"{"name": "other"}"#,
        );
        write("lib/node_modules/other/x.js", "");
        write("work/package.json", "{}");
        write("work/tools/package.json", npm);
        write("work/tools/x.js", "");
        write("work/node_modules/npm/package.json", npm);
        write("work/node_modules/npm/x.js", "");
        write("work/a/package.json", "{}");
        let around = |directory: &str| Around {
            home: Some(root.clone()),
            directory: root.join(directory),
        };
        for (file, directory, expected) in [
            ("lib/node_modules/npm/bin/npm-cli.js", "work", true),
            ("lib/node_modules/npm/node_modules/a/a.js", "work", true),
            ("lib/node_modules/other/x.js", "work", false),
            ("lib/node_modules/npm/none.js", "work", false),
            ("work/tools/x.js", "work", false),
            ("work/node_modules/npm/x.js", "work", false),
            ("work/node_modules/npm/x.js", "work/a", false),
            ("lib/node_modules/npm/bin/npm-cli.js", "", true),
        ] {
            let found = is_manager(&root.join(file), &around(directory));
            assert_eq!(found, expected, "{file} from {directory}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
