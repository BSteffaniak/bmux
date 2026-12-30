//! `bmux-js run NAME`: scripts of a `package.json`.
//!
//! `run_script_cases.json` has the arguments, and `run_script_cases.out` what `npm run` of npm 11
//! prints for them with Node 24. The ignored test compares that with the npm in `PATH`, and with
//! `BMUX_JS_RECORD=1` it writes the file.
#![cfg(unix)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::fmt::Write as _;
use std::io::Write as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use bmux_pty::{PtyCommand, PtyEvent, PtySize};
use bmux_test_tmp::FixtureDir;

const OWN: &str = env!("CARGO_BIN_EXE_bmux-js");
const CASES: &str = include_str!("run_script_cases.json");
const RECORDED: &str = include_str!("run_script_cases.out");

const FILES: [(&str, &str); 8] = [
    (
        "args.js",
        "console.log(JSON.stringify(process.argv.slice(2)))",
    ),
    (
        "env.js",
        "const { env } = process, path = require('path');
         for (const name of Object.keys(env).sort()) {
           if (/^npm_(?:package|lifecycle|command)/.test(name)) console.log(`${name}=${env[name]}`);
         }
         console.log(env.INIT_CWD, process.cwd() === env.INIT_CWD);
         const bins = env.PATH.split(':').filter((one) => one.endsWith('node_modules/.bin'));
         console.log(bins[0], bins[1] === path.resolve('../node_modules/.bin'), bins.at(-1));
         console.log(env.NODE === env.npm_node_execpath, !!env.npm_execpath, process.version);",
    ),
    (
        "grandchild.js",
        "const { execFileSync, execSync, spawnSync } = require('child_process');
         const code = 'console.log(process.version)';
         process.stdout.write(execFileSync('node', ['-e', code]));
         process.stdout.write(execSync(`node -e '${code}'`));
         process.stdout.write(spawnSync(process.execPath, ['-e', code]).stdout);
         process.stdout.write(execSync('tool from a grandchild'));",
    ),
    ("first.js", "console.log('first', process.argv.length)"),
    (
        "first.mjs",
        "await new Promise((resolve) => setTimeout(resolve, 5)); console.log('then')",
    ),
    ("lib/index.js", "console.log('in a directory')"),
    ("same", "console.log('the file')"),
    (
        "tool.js",
        "#!/usr/bin/env node\nconsole.log('tool', process.argv.slice(2))",
    ),
];

/// A home and a project in it.
struct Place(FixtureDir);

impl Place {
    fn new(name: &str) -> Self {
        let name = format!("bmux-js-run-{name}-{}", std::process::id());
        let place = Self(FixtureDir::create(&name).unwrap());
        place.write("p/package.json", include_str!("run_script_package.json"));
        for (name, text) in FILES {
            place.write(&format!("p/{name}"), text);
        }
        place.mode("p/tool.js", 0o755);
        std::fs::create_dir_all(place.path("p/node_modules/.bin")).unwrap();
        symlink("../../tool.js", place.path("p/node_modules/.bin/tool")).unwrap();
        place
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().canonicalize().unwrap().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn mode(&self, name: &str, mode: u32) {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(self.path(name), mode).unwrap();
    }

    /// `program` in the project, with nothing of the person's but `PATH`.
    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.path(""))
            .env("TMPDIR", bmux_test_tmp::root())
            .env("NO_UPDATE_NOTIFIER", "1")
            .current_dir(self.path("p"))
            .stdin(Stdio::null());
        command
    }

    fn own(&self, arguments: &[&str]) -> Command {
        let mut command = self.command(OWN);
        command.arg("run").args(arguments);
        command
    }

    fn run(&self, arguments: &[&str]) -> (i32, String, String) {
        ended(&self.own(arguments).output().unwrap())
    }

    /// The same without the lines that name the script.
    fn out(&self, arguments: &[&str]) -> String {
        let (code, out, err) = self.run(arguments);
        assert_eq!((code, err.as_str()), (0, ""), "{arguments:?}: {out}");
        let (_, out) = out.split_once("\n\n").unwrap();
        out.trim_end().to_string()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = self.0.remove();
    }
}

fn ended(output: &Output) -> (i32, String, String) {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let status = output.status;
    let code = status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal));
    (code.unwrap(), text(&output.stdout), text(&output.stderr))
}

fn all_cases(place: &Place, program: &str) -> String {
    let cases: Vec<Vec<String>> = cases();
    let mut all = String::new();
    for case in cases {
        let mut command = place.command(program);
        command.arg("run").args(&case).stdin(Stdio::piped());
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        // Most do not read it.
        let _ = child.stdin.take().unwrap().write_all(b"input\n");
        let (code, out, err) = ended(&child.wait_with_output().unwrap());
        let place = place.path("");
        let out = out.replace(place.to_str().unwrap(), "HOME/");
        // What the shell calls itself is its own.
        let err = in_one_way(&err.replace("/bin/sh: ", "sh: "));
        writeln!(all, "### {case:?}\n{out}[{code}] {}", err.trim_end()).unwrap();
    }
    all
}

/// Each kind of `sh` has words of its own for a command that is not there.
fn in_one_way(told: &str) -> String {
    let line = |line: &str| {
        let name = line.strip_prefix("sh: ")?.strip_suffix("not found")?;
        let name = name.trim_end_matches("command ").strip_suffix(": ")?;
        let name = name.rsplit(": ").next()?;
        Some(format!("sh: {name}: not found"))
    };
    let lines = told
        .lines()
        .map(|one| line(one).unwrap_or_else(|| one.to_string()));
    lines.collect::<Vec<_>>().join("\n")
}

/// The lists of texts in a JSON file, read by the engine itself.
fn cases() -> Vec<Vec<String>> {
    let code = format!(
        "for (const one of {CASES}) console.log(one.map((t) => encodeURIComponent(t)).join(' ') + '.')"
    );
    let output = Command::new(OWN).args(["-e", &code]).output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let decoded = |text: &str| {
        let mut bytes = Vec::new();
        let mut rest = text.bytes();
        while let Some(byte) = rest.next() {
            if byte == b'%' {
                let digits = [rest.next().unwrap(), rest.next().unwrap()];
                let digits = std::str::from_utf8(&digits).unwrap();
                bytes.push(u8::from_str_radix(digits, 16).unwrap());
            } else {
                bytes.push(byte);
            }
        }
        String::from_utf8(bytes).unwrap()
    };
    let lines = text.lines().map(|line| line.strip_suffix('.').unwrap());
    lines
        .map(|line| line.split(' ').map(decoded).collect())
        .collect()
}

#[test]
fn scripts_do_what_they_do_with_npm() {
    let place = Place::new("cases");
    let found = all_cases(&place, OWN);
    let split = |text: &str| -> Vec<String> { text.split("### ").map(str::to_string).collect() };
    let (found, expected) = (split(&found), split(RECORDED));
    assert_eq!(found.len(), expected.len());
    let mut failed = String::new();
    for (found, expected) in found.iter().zip(&expected) {
        if found != expected {
            writeln!(failed, "expected:\n{expected}\nfound:\n{found}").unwrap();
        }
    }
    assert!(failed.is_empty(), "{failed}");
}

#[test]
#[ignore = "needs npm, and Node in the version of the recording"]
fn npm_does_what_is_recorded() {
    let place = Place::new("npm");
    let found = all_cases(&place, "npm");
    if std::env::var_os("BMUX_JS_RECORD").is_some() {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/run_script_cases.out");
        std::fs::write(file, &found).unwrap();
    } else {
        assert_eq!(found, RECORDED);
    }
}

/// A Node that says so, in a directory for `PATH`.
fn other_node(place: &Place) -> String {
    place.write("other/node", "#!/bin/sh\necho \"another node: $*\"\n");
    place.mode("other/node", 0o755);
    let path = std::env::var("PATH").unwrap();
    format!("{}:{path}", place.path("other").display())
}

#[test]
fn node_is_this_program_unless_the_installed_one_is_asked_for() {
    let place = Place::new("node");
    let path = other_node(&place);
    place.write(
        "p/package.json",
        r#"{"scripts": {
            "version": "node -p process.versions.bmux.length",
            "names": "node -p \"require('path').basename(process.execPath) + ' ' + (process.argv[0] === process.execPath) + ' ' + (process.execPath === process.env.NODE)\"",
            "fork": "node fork.js",
            "again": "$npm_execpath run version",
            "nested": "node nested.js"
        }}"#,
    );
    place.write(
        "p/fork.js",
        "if (process.send) process.send([process.versions.bmux.length > 0, process.execArgv]);
         else require('child_process').fork(__filename, { execArgv: ['--no-warnings'] }).on('message', (m) => console.log(m));",
    );
    // A `node` that a package brings does not come first.
    place.write("p/node_modules/.bin/node", "#!/bin/sh\necho a package\n");
    place.mode("p/node_modules/.bin/node", 0o755);
    let run = |arguments: &[&str]| {
        let output = place.own(arguments).env("PATH", &path).output().unwrap();
        let (code, out, err) = ended(&output);
        assert_eq!((code, err.as_str()), (0, ""), "{arguments:?}");
        out.lines().last().unwrap().to_string()
    };
    assert!(run(&["version"]).parse::<u32>().is_ok());
    assert_eq!(run(&["names"]), "node true true");
    assert_eq!(run(&["fork"]), "[ true, [ '--no-warnings' ] ]");
    assert_eq!(run(&["again"]), run(&["version"]));
    let other = "another node: -p process.versions.bmux.length";
    // (The package's comes first there, as with npm.)
    std::fs::remove_file(place.path("p/node_modules/.bin/node")).unwrap();
    assert_eq!(run(&["--installed-node", "version"]), other);

    let without = place
        .own(&["--installed-node", "version"])
        .env("PATH", "/no/such")
        .output();
    let (code, out, err) = ended(&without.unwrap());
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(
        err.contains("no `node` in PATH, which --installed-node"),
        "{err}"
    );
    // Without Node, all goes on.
    let without = place.own(&["version"]).env("PATH", "/no/such").output();
    assert_eq!(ended(&without.unwrap()).0, 0);
}

/// npm and what it installs are for Node.
#[test]
fn installing_is_for_the_installed_node() {
    let place = Place::new("install");
    let path = other_node(&place);
    place.write("lib/node_modules/npm/package.json", r#"{"name": "npm"}"#);
    place.write(
        "lib/node_modules/npm/bin/npm-cli.js",
        "#!/usr/bin/env node\nconsole.log('here')",
    );
    place.mode("lib/node_modules/npm/bin/npm-cli.js", 0o755);
    symlink(
        "../lib/node_modules/npm/bin/npm-cli.js",
        place.path("other/npm"),
    )
    .unwrap();
    place.write(
        "p/package.json",
        r#"{"scripts": {
            "npm": "npm ci --x",
            "script": "npm_command=ci npm_lifecycle_event=postinstall node install.js",
            "tool": "npm_command=exec npm_lifecycle_event=npx node args.js a",
            "postinstall": "node args.js b"
        }}"#,
    );
    let run = |name: &str, path: &str| {
        let output = place.own(&[name]).env("PATH", path).output().unwrap();
        let (code, out, err) = ended(&output);
        assert_eq!((code, err.as_str()), (0, ""), "{name}");
        out.lines().last().unwrap().to_string()
    };
    let npm = place.path("other/npm");
    assert_eq!(
        run("npm", &path),
        format!("another node: {} ci --x", npm.display())
    );
    assert_eq!(run("script", &path), "another node: install.js");
    assert_eq!(run("tool", &path), "[\"a\"]");
    assert_eq!(run("postinstall", &path), "[\"b\"]");
    // Without one, npm runs here and may say itself what is wrong.
    std::fs::remove_file(place.path("other/node")).unwrap();
    let path = format!("{}:/usr/bin:/bin", place.path("other").display());
    if !Path::new("/usr/bin/node").exists() && !Path::new("/bin/node").exists() {
        assert_eq!(run("npm", &path), "here");
    }
}

#[test]
fn a_name_is_a_script_or_a_file() {
    let place = Place::new("names");
    let ran = |arguments: &[&str]| {
        let (code, out, err) = place.run(arguments);
        assert_eq!((code, err.as_str()), (0, ""), "{arguments:?}");
        out.lines().last().unwrap_or_default().to_string()
    };
    assert_eq!(ran(&["same"]), "the script");
    assert_eq!(ran(&["./same"]), "the file");
    assert_eq!(ran(&["args.js", "--", "x"]), "[\"--\",\"x\"]");
    assert_eq!(ran(&["file.js"]), "a script like a file");
    place.write("p/file.js", "console.log('a file')");
    assert_eq!(ran(&["file.js"]), "a file");
    assert_eq!(ran(&["-e", "console.log(1)", "same"]), "1");
    assert_eq!(ran(&["--max-heap", "64", "args.js"]), "[]");
    // From below, for the package that is nearest.
    place.write(
        "p/packages/a/package.json",
        r#"{"scripts": {"same": "echo a; pwd"}}"#,
    );
    std::fs::create_dir_all(place.path("p/packages/a/src")).unwrap();
    std::fs::create_dir_all(place.path("p/packages/b")).unwrap();
    let inside = |directory: &str| {
        let output = place
            .own(&["same"])
            .current_dir(place.path(directory))
            .output();
        ended(&output.unwrap()).1
    };
    let inner = place.path("p/packages/a");
    assert!(inside("p/packages/a/src").ends_with(&format!("a\n{}\n", inner.display())));
    assert!(inside("p/packages/b").ends_with("the script\n"));
    // Without `run` it is a file as ever.
    let output = place.command(OWN).arg("same").output().unwrap();
    assert_eq!(ended(&output).1, "the file\n");
}

#[test]
fn what_is_not_there_is_told() {
    let place = Place::new("missing");
    let (code, out, err) = place.run(&["arg"]);
    assert_eq!((code, out.as_str()), (1, ""));
    let file = place.path("p/package.json");
    let start = format!("error: There is no script 'arg' in {}", file.display());
    assert!(err.starts_with(&start), "{err}");
    assert!(
        err.contains("Did you mean 'args'?") && err.contains("Its scripts: args, inner"),
        "{err}"
    );
    let (code, _, err) = place.run(&["none.js"]);
    assert_eq!(code, 1);
    assert!(err.starts_with("Cannot run 'none.js'"), "{err}");

    place.write("p/package.json", "{\"scripts\": {");
    let (code, out, err) = place.run(&["build"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(
        err.starts_with(&format!("error: Cannot read {}: ", file.display())),
        "{err}"
    );

    place.write("p/args", "console.log('a file')");
    std::fs::remove_file(&file).unwrap();
    let (code, _, err) = place.run(&["build"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("There is no file 'build', and no package.json"),
        "{err}"
    );
    assert_eq!(place.run(&["args"]).1, "a file\n");
    let (code, _, err) = place.run(&[]);
    assert_eq!(code, 1);
    assert!(err.contains("no package.json"), "{err}");
}

#[test]
fn scripts_are_listed_with_their_control_characters_escaped() {
    let place = Place::new("list");
    place.write(
        "p/package.json",
        r#"{"name": "n\u001b[2J", "version": "1", "scripts": {"b\u001b[31m": "echo \u001b]0;x\u0007\necho 2", "a": "x"}}"#,
    );
    let (code, out, err) = place.run(&[]);
    assert_eq!((code, err.as_str()), (0, ""));
    let expected = "Scripts in n\u{fffd}[2J@1, for `bmux js run NAME`:\n  b\u{fffd}[31m\n    \
                    echo \u{fffd}]0;x\u{fffd}\n    echo 2\n  a\n    x\n";
    assert_eq!(out, expected);
    let (_, out, _) = place.run(&["b\u{1b}[31m", "\u{1b}c"]);
    let banner = out.split("\n\n").next().unwrap();
    assert!(!banner.contains('\u{1b}'), "{banner:?}");
    let (_, _, err) = place.run(&["\u{1b}c"]);
    assert!(!err.contains('\u{1b}'), "{err:?}");
    // Code that comes in still runs.
    let mut child = place
        .own(&[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"console.log('in')")
        .unwrap();
    assert_eq!(ended(&child.wait_with_output().unwrap()).1, "in\n");
}

#[test]
fn restrictions_are_never_lost() {
    let place = Place::new("restricted");
    for options in [
        &["--permission"][..],
        &["--permission", "--allow-child-process"],
        &["--max-heap", "64"],
        &["--time-limit=5"],
    ] {
        let (code, out, err) = place.run(&[options, &["args"]].concat());
        assert_eq!((code, out.as_str()), (2, ""), "{options:?}");
        assert!(err.contains("cannot be used with a script"), "{err}");
    }
    let (code, _, err) = place.run(&["--installed-node", "args.js"]);
    assert_eq!(code, 2, "{err}");
    place.write(
        "p/package.json",
        r#"{"scripts": {"node": "node --permission --allow-fs-read=/no/such -p \"try { require('fs').readFileSync('args.js') } catch (e) { e.code }\""}}"#,
    );
    assert_eq!(place.out(&["node"]), "ERR_ACCESS_DENIED");
}

#[test]
fn a_node_that_others_can_replace_is_not_used() {
    let place = Place::new("others");
    assert_eq!(place.out(&["args"]), "[]");
    let names = place.path(if cfg!(target_os = "macos") {
        "Library/Application Support/bmux/js/names"
    } else {
        ".local/share/bmux/js/names"
    });
    std::fs::set_permissions(&names, std::fs::Permissions::from_mode(0o777)).unwrap();
    let (code, out, err) = place.run(&["args"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(err.contains("cannot stand in for `node`"), "{err}");
}

#[test]
fn runs_at_the_same_time_share_the_link() {
    let place = Place::new("many");
    let children: Vec<Child> = (0..8)
        .map(|_| {
            place
                .own(&["args", "x"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let (code, out, _) = ended(&child.wait_with_output().unwrap());
        assert_eq!(code, 0);
        assert!(out.ends_with("[\"x\"]\n"), "{out}");
    }
}

fn wait_for(file: &Path) -> String {
    let begin = Instant::now();
    loop {
        match std::fs::read_to_string(file) {
            Ok(text) if text.ends_with('\n') => return text,
            _ => assert!(
                begin.elapsed() < Duration::from_secs(30),
                "it does not start"
            ),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Signals to this program alone reach the script, and nothing follows after `SIGTERM`.
#[test]
fn signals_are_passed_on() {
    let place = Place::new("signals");
    place.write(
        "p/package.json",
        r#"{"scripts": {
            "prea": "trap 'echo asked; exit 0' TERM INT; echo x > ready; while :; do sleep 0.05; done",
            "a": "echo main"
        }}"#,
    );
    for (signal, expected, end) in [
        // As with npm: the script took it, and what follows runs.
        ("INT", "asked\n\n> a\n> echo main\n\nmain\n", 0),
        ("TERM", "asked\n", 143),
    ] {
        let _ = std::fs::remove_file(place.path("p/ready"));
        let mut command = place.own(&["a"]);
        // Its own group is not that of the terminal.
        command.stdout(Stdio::piped()).process_group(0);
        let child = command.spawn().unwrap();
        wait_for(&place.path("p/ready"));
        let id = child.id().to_string();
        let killed = Command::new("kill")
            .args([&format!("-{signal}"), &id])
            .status();
        assert!(killed.unwrap().success());
        let (code, out, _) = ended(&child.wait_with_output().unwrap());
        assert_eq!(code, end, "{signal}: {out}");
        assert!(out.ends_with(expected), "{signal}: {out}");
    }
}

/// Ctrl-C in a terminal goes to all that runs there, so nothing passes it on once more.
#[test]
fn an_interrupt_of_the_terminal_comes_once() {
    // (`exec`, as some kinds of `sh` stay and end by the signal themselves.)
    let place = Place::new("terminal");
    place.write(
        "p/count.js",
        "let count = 0;
         process.on('SIGINT', () => count++);
         console.log('ready');
         setTimeout(() => { console.log('heard', String(count)); process.exit(5); }, 700);",
    );
    place.write(
        "p/package.json",
        r#"{"scripts": {
            "count": "exec node count.js",
            "die": "node -e \"console.log('ready'); setTimeout(() => {}, 100000)\"",
            "postdie": "echo more"
        }}"#,
    );
    for (name, code, signal) in [("count", Some(5), None), ("die", None, Some(2))] {
        let command = PtyCommand::new(OWN)
            .args(["run", name])
            .env("HOME", place.path(""))
            .env("NO_COLOR", "1")
            .current_dir(place.path("p"));
        let mut child = command.spawn(PtySize::new(80, 24)).unwrap();
        let mut out = String::new();
        let mut is_pressed = false;
        let end = loop {
            match child.next_event_timeout(Duration::from_secs(30)) {
                Some(PtyEvent::Output(bytes)) => out += &String::from_utf8_lossy(&bytes),
                Some(PtyEvent::Exited(end)) => break end,
                other => panic!("{other:?}: {out}"),
            }
            if !is_pressed && out.contains("ready\r\n") {
                is_pressed = true;
                child.writer().unwrap().write(*b"\x03").unwrap();
            }
        };
        assert_eq!((end.code(), end.signal()), (code, signal), "{out}");
        assert_eq!(out.contains("heard 1"), name == "count", "{out}");
        assert!(!out.contains("echo more"), "{out}");
    }
}

/// Without npm and others, their names run scripts and installed commands.
#[test]
fn managers_that_are_not_there_run_scripts() {
    let place = Place::new("managers");
    place.write(
        "p/package.json",
        r#"{"name": "p", "version": "1.0.0", "scripts": {
            "npm": "npm run args -- --a 'b c'",
            "silent": "npm run -s args x && npm -s run twice",
            "twice": "npm run args y",
            "test": "node args.js test",
            "t": "npm t && npm run none --if-present",
            "npx": "npx --no-install tool a '$b' && npm exec -- tool --c",
            "inside": "cd sub && npx tool here",
            "yarn": "yarn args --a && yarn run tool b && pnpm args --c && pnpm run test",
            "nested": "node -e \"require('child_process').execSync('npm run -s args z', { stdio: 'inherit' })\"",
            "restricted": "NODE_OPTIONS='--permission --allow-fs-read=.' npm run write",
            "write": "node -p \"try { require('fs').writeFileSync('new', '') } catch (e) { '[' + e.code }\"",
            "missing": "npm run arg",
            "publish": "npm publish",
            "audit": "npx npm@'>=10.2' audit",
            "nowhere": "npx prettier .",
            "install-new": "npm install left-pad",
            "ci": "npm ci",
            "fails": "npm run bad",
            "bad": "exit 3",
            "args": "node args.js"
        }}"#,
    );
    place.write("p/sub/file", "");
    // Shells and their tools, but no Node.
    let tools = place.path("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let find = |name: &str| {
        let path = std::env::var_os("PATH").unwrap();
        let mut all = std::env::split_paths(&path).map(|directory| directory.join(name));
        all.find(|file| file.exists()).unwrap()
    };
    symlink(find("env"), tools.join("env")).unwrap();
    symlink(find("sh"), tools.join("sh")).unwrap();
    let run = |name: &str| ended(&place.own(&[name]).env("PATH", &tools).output().unwrap());
    let lines = |name: &str| {
        let (code, out, err) = run(name);
        assert_eq!((code, err.as_str()), (0, ""), "{name}: {out}");
        let lines = out.lines().filter(|line| line.starts_with(['[', 't']));
        lines.collect::<Vec<_>>().join(" ")
    };
    assert_eq!(lines("npm"), r#"["--a","b c"]"#);
    assert_eq!(lines("t"), r#"["test"]"#);
    assert_eq!(lines("npx"), "tool [ 'a', '$b' ] tool [ '--c' ]");
    assert_eq!(lines("inside"), "tool [ 'here' ]");
    assert_eq!(lines("yarn"), r#"["--a"] tool [ 'b' ] ["--c"] ["test"]"#);
    assert_eq!(lines("nested"), r#"["z"]"#);
    assert_eq!(lines("restricted"), "[ERR_ACCESS_DENIED");
    // One script is named, and those of the silent ones are not.
    assert_eq!(lines("silent"), r#"["x"] ["y"]"#);
    assert_eq!(run("silent").1.matches("\n> ").count(), 2);

    for (name, expected) in [
        ("missing", "npm: There is no script 'arg' in "),
        (
            "publish",
            "npm: 'npm publish' needs npm itself, which is not installed",
        ),
        (
            "audit",
            "npx: There is no command 'npm@>=10.2' in node_modules/.bin, and",
        ),
        (
            "nowhere",
            "npx: There is no command 'prettier' in node_modules/.bin, and",
        ),
        ("install-new", "npm: 'npm install' needs npm itself"),
        ("ci", "npm: There is no package-lock.json in "),
    ] {
        let (code, _, err) = run(name);
        assert_eq!(code, 1, "{name}");
        assert!(err.starts_with(expected), "{name}: {err}");
        if name != "missing" {
            assert_eq!(err.lines().count(), 1, "{err}");
        }
    }
    assert_eq!(run("fails").0, 3);
    place.write(
        "p/package-lock.json",
        r#"{"name": "p", "version": "1.0.0", "lockfileVersion": 3, "packages": {"": {"name": "p", "version": "1.0.0"}}}"#,
    );
    let (code, out, err) = run("ci");
    assert_eq!((code, err.as_str()), (0, ""), "{out}");

    // An installed one goes first.
    place.write("tools/npm", "#!/bin/sh\necho \"[installed] $*\"\n");
    place.mode("tools/npm", 0o755);
    assert_eq!(lines("npm"), "[installed] run args -- --a b c");
}

/// A project with workspaces for npm, yarn and pnpm.
fn with_workspaces(name: &str) -> Place {
    let place = Place::new(name);
    let echo = |text: &str| format!("echo \"{text} $npm_lifecycle_event ${{PWD##*/}}\"");
    let package = |fields: &str, scripts: &[(&str, &str)]| {
        let scripts = scripts.iter();
        let scripts: Vec<String> = scripts
            .map(|(name, text)| format!("{name:?}: {:?}", echo_or(text, &echo)))
            .collect();
        format!("{{{fields} \"scripts\": {{{}}}}}", scripts.join(", "))
    };
    place.write(
        "p/package.json",
        &package(
            r#""name": "root", "version": "1.0.0", "workspaces": ["packages/*", "tools/x"],"#,
            &[
                ("build", "+root"),
                (
                    "npm",
                    "npm run build -w b && npm run only --workspaces --if-present",
                ),
                (
                    "npm-root",
                    "npm run -s build -w @s/a --include-workspace-root",
                ),
                ("npm-exec", "npm exec -w b -- tool $PWD"),
                ("npm-none", "npm run build -w c"),
                (
                    "yarn",
                    "yarn workspace @s/a run build && yarn workspaces run build",
                ),
                ("yarn-none", "yarn workspace a build"),
                (
                    "pnpm",
                    "pnpm -r run build && pnpm --filter a build && pnpm -w only-root",
                ),
                ("pnpm-fail", "pnpm -r fail"),
                ("pnpm-none", "pnpm -r nothing && pnpm --filter c build"),
                ("pnpm-hard", "pnpm --filter './packages/*' build"),
                ("only-root", "+only"),
            ],
        ),
    );
    place.write(
        "p/packages/a/package.json",
        &package(
            r#""name": "@s/a", "version": "1.0.0", "dependencies": {"b": "workspace:*"},"#,
            &[("prebuild", "+pre"), ("build", "+a"), ("fail", "exit 3")],
        ),
    );
    place.write(
        "p/packages/b/package.json",
        &package(
            r#""name": "b", "version": "2.0.0","#,
            &[("build", "+b"), ("fail", "exit 4"), ("only", "+only")],
        ),
    );
    place.write("p/tools/x/package.json", &package("", &[("build", "+x")]));
    place.write(
        "p/pnpm-workspace.yaml",
        "packages: [tools/x, 'packages/*']\n",
    );
    place
}

/// `+TEXT` prints that with the script and the directory.
fn echo_or(text: &str, echo: &impl Fn(&str) -> String) -> String {
    text.strip_prefix('+')
        .map_or_else(|| text.to_string(), echo)
}

/// The lines that a script of [`with_workspaces`] printed.
fn printed(out: &str) -> Vec<&str> {
    let starts = ["root ", "a ", "b ", "x ", "pre ", "only ", "tool "];
    let lines = out.lines().map(str::trim_end);
    lines
        .filter(|line| starts.iter().any(|start| line.starts_with(start)))
        .collect()
}

#[test]
fn scripts_run_in_workspaces() {
    let place = with_workspaces("workspaces");
    for (arguments, expected) in [
        ("-w b build one", "b build b one"),
        ("--workspace=packages/a build", "pre prebuild a|a build a"),
        ("-w x -w b build", "x build x|b build b"),
        (
            "--workspaces --include-workspace-root build",
            "root build p|pre prebuild a|a build a|b build b|\
             x build x",
        ),
        ("--workspaces --if-present only", "only only b"),
        ("-ws --if-present only", "only only b"),
        ("-w b -ws --if-present only", "only only b"),
        ("-w b build -ws", "b build b -ws"),
        ("--if-present nothing", ""),
    ] {
        let words: Vec<&str> = arguments.split(' ').collect();
        let (code, out, err) = place.run(&words);
        assert_eq!((code, err.as_str()), (0, ""), "{arguments}: {out}");
        assert_eq!(printed(&out).join("|"), expected, "{arguments}");
    }
    // From inside of one.
    let inside = |arguments: &[&str]| {
        let mut command = place.own(arguments);
        command.current_dir(place.path("p/packages/a"));
        ended(&command.output().unwrap())
    };
    let (_, out, _) = inside(&["-w", "b", "build"]);
    assert_eq!(printed(&out), ["b build b"]);
    let (_, out, _) = inside(&["--workspaces", "build"]);
    assert_eq!(printed(&out).len(), 2, "{out}");

    // The others run, too, and the last that failed counts.
    let (code, out, err) = place.run(&["--workspaces", "fail"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("exit 3") && out.contains("exit 4"), "{out}");
    assert!(
        err.starts_with("error: There is no script 'fail' in ") && err.contains("tools/x"),
        "{err}"
    );
    assert_eq!(place.run(&["-w", "@s/a", "fail"]).0, 3);
    for (arguments, expected) in [
        (
            &["-w", "c", "build"][..],
            "error: There is no workspace 'c'. There are: @s/a, b, x\n",
        ),
        (
            &["--permission", "-w", "b", "build"],
            "error: --permission cannot be used",
        ),
        (
            &["-w", "b", "--", "--build"],
            "error: --workspace needs a script",
        ),
    ] {
        let (code, _, err) = place.run(arguments);
        assert_ne!(code, 0);
        assert!(err.starts_with(expected), "{err}");
    }
    let (code, out, _) = place.run(&["--workspaces"]);
    assert_eq!((code, out.matches("Scripts in ").count()), (0, 3), "{out}");

    let place = Place::new("no-workspaces");
    let (code, _, err) = place.run(&["--workspaces", "args"]);
    assert_eq!(code, 1);
    assert!(
        err.starts_with("error: package.json lists no workspaces"),
        "{err}"
    );
}

/// npm, yarn and pnpm each have their own words for that.
#[test]
fn managers_that_are_not_there_know_workspaces() {
    let place = with_workspaces("managers-workspaces");
    let tools = place.path("tools");
    std::fs::create_dir_all(&tools).unwrap();
    symlink("/bin/sh", tools.join("sh")).unwrap();
    let run = |name: &str| ended(&place.own(&[name]).env("PATH", &tools).output().unwrap());
    for (name, expected) in [
        ("npm", "b build b|only only b"),
        ("npm-root", "root build p|pre prebuild a|a build a"),
        (
            "yarn",
            "pre prebuild a|a build a|pre prebuild a|\
             a build a|b build b|x build x",
        ),
        // What another needs goes first.
        (
            "pnpm",
            "b build b|x build x|pre prebuild a|a build a|\
             pre prebuild a|a build a|only only-root p",
        ),
        ("pnpm-none", ""),
    ] {
        let (code, out, err) = run(name);
        assert_eq!((code, err.as_str()), (0, ""), "{name}: {out}");
        assert_eq!(printed(&out).join("|"), expected, "{name}");
    }
    assert!(run("npm-exec").1.contains("tool [ '"));
    let (_, out, _) = run("pnpm-none");
    assert!(out.contains("None of the selected packages has a \"nothing\" script"));
    assert!(out.contains("No projects matched the filters"), "{out}");
    // It ends with the first.
    let (code, out, _) = run("pnpm-fail");
    assert_eq!(code, 4, "{out}");
    assert!(!out.contains("exit 3"), "{out}");
    for (name, expected) in [
        ("npm-none", "npm: There is no workspace 'c'. There are: "),
        ("yarn-none", "yarn: There is no workspace 'a'. There are: "),
        (
            "pnpm-hard",
            "pnpm: The filter './packages/*' needs pnpm itself, which is not installed",
        ),
    ] {
        let (code, _, err) = run(name);
        assert_eq!(code, 1, "{name}");
        assert!(err.starts_with(expected), "{name}: {err}");
    }
}
