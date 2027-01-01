//! Node's `--conditions`: which files of packages programs get.
//!
//! `conditions_cases.txt` holds files, and then arguments of runs with what Node 24 prints for
//! them (variables come first, `_` is a space there).
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use bmux_test_tmp::FixtureDir;

/// Names, and what belongs to them.
fn parts() -> Vec<(String, String)> {
    let all = include_str!("conditions_cases.txt").replace("\r\n", "\n");
    let parts = all.strip_prefix("=== ").unwrap().trim_end().split("\n=== ");
    let split = parts.map(|part| part.split_once('\n').unwrap());
    split
        .map(|(name, text)| (name.to_string(), format!("{text}\n")))
        .collect()
}

/// A directory with the files, which is gone after the test.
struct Files(FixtureDir);

impl Files {
    fn new(name: &str) -> Self {
        let name = format!("bmux-js-conditions-{name}-{}", std::process::id());
        let directory = FixtureDir::create(&name).unwrap();
        for (name, text) in parts() {
            if !name.starts_with("RUN ") {
                let path = directory.path().join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
        }
        Self(directory)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    /// Everything that `bmux-js` prints for `arguments`.
    fn run<'a>(&self, arguments: impl IntoIterator<Item = &'a str>) -> String {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bmux-js"));
        command.current_dir(self.path()).stdin(Stdio::null());
        command.env("NO_COLOR", "1").env("NODE_NO_WARNINGS", "1");
        command.env_remove("NODE_OPTIONS");
        // For the links by which scripts start this program.
        command.env("XDG_DATA_HOME", self.path().join("data"));
        let mut arguments = arguments.into_iter().peekable();
        if let Some((name, value)) = arguments.peek().and_then(|first| first.split_once('='))
            && name == "NODE_OPTIONS"
        {
            command.env(name, value.replace('_', " "));
            arguments.next();
            command.arg("--as-node");
        }
        let output = command.args(arguments).output().unwrap();
        let texts = [&output.stdout, &output.stderr].map(|text| String::from_utf8_lossy(text));
        texts.concat().replace("\r\n", "\n")
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = self.0.remove();
    }
}

#[test]
fn packages_give_the_files_that_they_give_in_node() {
    let files = Files::new("node");
    let mut wrong = String::new();
    for (name, expected) in parts() {
        let Some(line) = name.strip_prefix("RUN ") else {
            continue;
        };
        let words = line.split(' ');
        let printed = if line.starts_with("NODE_OPTIONS=") {
            files.run(words)
        } else {
            files.run(std::iter::once("--as-node").chain(words))
        };
        if printed != expected {
            let _ = write!(wrong, "{name}\nprinted:\n{printed}recorded:\n{expected}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// `bmux js` has the option, too, since scripts give it to others that they start by
/// `process.execPath`. It does not look for it in `NODE_OPTIONS`.
#[test]
fn bmux_js_takes_them_too() {
    let files = Files::new("own");
    let printed = files.run(["-C", "one", "main.cjs"]);
    assert_eq!(
        printed,
        "main one plain x1 [\"-C\",\"one\"] one.js two.js one one\n"
    );
    let code = "const { fork } = require('child_process');\
                process.env.NODE_OPTIONS = '--conditions=one';\
                fork('./main.cjs', ['a']).on('exit', () => \
                fork('./main.cjs', ['b'], { execArgv: ['--conditions', 'two'] }));";
    assert_eq!(
        files.run(["-e", code]),
        "a plain plain x0 [] plain.js two.js plain plain\n\
         b two plain x0 [\"--conditions\",\"two\"] two.js two.js two, imported plain\n"
    );
}
