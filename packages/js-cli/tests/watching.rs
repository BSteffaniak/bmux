//! `node --watch`, `--watch-path` and `node --test --watch`. The ignored test does the same with
//! the `node` of `PATH`, for which it was written down first.
#![cfg(unix)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::io::Read as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use bmux_test_tmp::FixtureDir;

const OWN: &str = env!("CARGO_BIN_EXE_bmux-js");
/// Nothing takes that long, not even on a busy machine.
const MOST: Duration = Duration::from_secs(60);

/// Files in a directory of their own, and what runs them.
struct Place {
    dir: FixtureDir,
    /// The program, or a link to it.
    program: PathBuf,
    is_node: bool,
}

impl Place {
    /// `program` is a real Node, or else this package is it.
    fn new(name: &str, program: Option<&str>) -> Self {
        let dir =
            FixtureDir::create(&format!("js-watching-{}-{name}", std::process::id())).unwrap();
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        let own = dir.path().join("bin/node");
        symlink(OWN, &own).unwrap();
        Self {
            dir,
            is_node: program.is_some(),
            program: program.map_or(own, PathBuf::from),
        }
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        if self.is_node {
            // It misses a file that is replaced a second time, and a change that comes before it
            // watches the file. Nothing tells when it does.
            std::thread::sleep(Duration::from_secs(1));
            std::fs::write(path, text).unwrap();
            return;
        }
        // In one step: nobody finds half of it, however busy the machine is.
        let part = self.dir.path().join("bin/part");
        std::fs::write(&part, text).unwrap();
        std::fs::rename(part, path).unwrap();
    }

    fn start(&self, arguments: &[&str]) -> Run {
        self.start_with(arguments, &[])
    }

    fn start_with(&self, arguments: &[&str], variables: &[(&str, &str)]) -> Run {
        let mut child = Command::new(&self.program)
            .args(arguments)
            .current_dir(self.dir.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.dir.path())
            .env("NO_COLOR", "1")
            .envs(variables.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let (send, pieces) = channel();
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(count @ 1..) = out.read(&mut bytes) {
                if send.send(bytes[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Run {
            child,
            pieces,
            unread: String::new(),
        }
    }
}

struct Run {
    child: Child,
    pieces: Receiver<Vec<u8>>,
    unread: String,
}

impl Run {
    /// What it prints up to the first `end`, and that.
    fn until(&mut self, end: &str) -> String {
        let last = Instant::now() + MOST;
        loop {
            if let Some(at) = self.unread.find(end) {
                let rest = self.unread.split_off(at + end.len());
                let said = std::mem::replace(&mut self.unread, rest);
                // It says so when the program takes longer to end.
                return said.replace("Waiting for graceful termination...\n", "");
            }
            let left = last.saturating_duration_since(Instant::now());
            let Ok(piece) = self.pieces.recv_timeout(left) else {
                panic!("no {end:?} in {:?}", self.unread);
            };
            self.unread.push_str(&String::from_utf8_lossy(&piece));
        }
    }

    fn signal(&self, name: &str) {
        let id = self.child.id().to_string();
        let done = Command::new("kill").args([name, &id]).status().unwrap();
        assert!(done.success());
    }

    fn ends_with(mut self, signal: &str) -> Option<i32> {
        self.signal(signal);
        let last = Instant::now() + MOST;
        while Instant::now() < last {
            if let Some(end) = self.child.try_wait().unwrap() {
                return end.code();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("it goes on");
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const DONE: &str = "Waiting for file changes before restarting...\n";

/// It runs again when a file changes that it loaded, and no other.
fn runs_again(node: Option<&str>) {
    let place = Place::new("again", node);
    place.write("a/dep.js", "exports.v = 1;");
    place.write("b/late.mjs", "console.log('late', 1);");
    place.write("other.js", "");
    place.write(
        "a.js",
        "console.log(require('./a/dep.js').v, process.argv.slice(2), process.execArgv, typeof process.send);
         import('./b/late.mjs');",
    );
    let mut run = place.start(&["--watch", "a.js", "x"]);
    let first = |v, late| {
        format!("{v} [ 'x' ] [] function\nlate {late}\nCompleted running 'a.js x'. {DONE}")
    };
    assert_eq!(run.until(DONE), first(1, 1));
    place.write("a/dep.js", "exports.v = 2;");
    assert_eq!(
        run.until(DONE),
        format!("Restarting 'a.js x'\n{}", first(2, 1))
    );
    place.write("b/late.mjs", "console.log('late', 2);");
    assert_eq!(
        run.until(DONE),
        format!("Restarting 'a.js x'\n{}", first(2, 2))
    );
    place.write("other.js", "1");
    place.write("a/more.js", "1");
    // It goes on after a failure.
    place.write("a/dep.js", "process.exit(3);");
    let failed = format!("Restarting 'a.js x'\nFailed running 'a.js x'. {DONE}");
    assert_eq!(run.until(DONE), failed);
    place.write("a/dep.js", "exports.v = 4;");
    assert_eq!(
        run.until(DONE),
        format!("Restarting 'a.js x'\n{}", first(4, 2))
    );
    assert_eq!(run.ends_with("-INT"), Some(0));
}

/// What runs on is ended first, as it wants.
fn ends_what_runs(node: Option<&str>) {
    let place = Place::new("ends", node);
    place.write("dep.js", "exports.v = 1;");
    place.write(
        "a.js",
        "for (const name of ['SIGTERM', 'SIGINT', 'SIGUSR2']) process.on(name, () => { console.log(name); process.exit(5); });
         setInterval(() => {}, 1000);
         console.log('up', require('./dep.js').v);",
    );
    let mut run = place.start(&["--watch", "a.js"]);
    run.until("up 1\n");
    place.write("dep.js", "exports.v = 2;");
    assert_eq!(run.until("up 2\n"), "Restarting 'a.js'\nSIGTERM\nup 2\n");
    assert_eq!(run.ends_with("-TERM"), Some(5));

    let mut run = place.start(&["--watch", "--watch-kill-signal=SIGUSR2", "a.js"]);
    run.until("up 2\n");
    place.write("dep.js", "exports.v = 3;");
    assert_eq!(run.until("up 3\n"), "Restarting 'a.js'\nSIGUSR2\nup 3\n");
    assert_eq!(run.ends_with("-INT"), Some(5));
}

/// With paths, only what is there counts.
fn paths_count(node: Option<&str>) {
    let place = Place::new("paths", node);
    place.write("sub/x.txt", "");
    place.write("dep.js", "");
    place.write(
        "a.js",
        "require('./dep.js'); console.log(typeof process.send);",
    );
    let mut run = place.start(&["--watch-path=./sub", "a.js"]);
    let said = format!("undefined\nCompleted running 'a.js'. {DONE}");
    assert_eq!(run.until(DONE), said);
    // (If this counted, too, it could run twice.)
    place.write("dep.js", "1");
    place.write("sub/x.txt", "1");
    assert_eq!(run.until(DONE), format!("Restarting 'a.js'\n{said}"));
    assert_eq!(run.ends_with("-INT"), Some(0));
}

/// Of files of tests, those run again that a change concerns.
fn tests_run_again(node: Option<&str>) {
    let place = Place::new("tests", node);
    place.write("dep.js", "exports.v = 1;");
    place.write(
        "a.test.js",
        "require('node:test').test('a' + require('./dep.js').v, () => {});",
    );
    place.write("b.test.js", "require('node:test').test('b', () => {});");
    let mut run = place.start(&["--test", "--watch", "--test-reporter=tap"]);
    let end = "# duration_ms";
    let names = |text: &str| {
        text.lines()
            .filter_map(|line| line.split_once("ok ").map(|(_, name)| name.to_string()))
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&run.until(end)), ["1 - a1", "2 - b"]);
    place.write("dep.js", "exports.v = 2;");
    assert_eq!(names(&run.until(end)), ["1 - a2"]);
    place.write("c.test.js", "require('node:test').test('c', () => {});");
    assert_eq!(names(&run.until(end)), ["1 - c"]);
    place.write(
        "c.test.js",
        "require('node:test').test('c', () => { throw 1; });",
    );
    assert_eq!(names(&run.until(end)), ["1 - c"]);
    assert_eq!(run.ends_with("-INT"), Some(1));
}

fn all_of_them(node: Option<&str>) {
    runs_again(node);
    ends_what_runs(node);
    paths_count(node);
    tests_run_again(node);
}

#[test]
#[ignore = "needs a Node"]
fn node_does_the_same() {
    all_of_them(Some("node"));
}

#[test]
fn a_program_runs_again_when_its_files_change() {
    runs_again(None);
}

#[test]
fn a_running_program_is_ended_first() {
    ends_what_runs(None);
}

#[test]
fn named_paths_are_watched() {
    paths_count(None);
}

#[test]
fn tests_run_again_when_their_files_change() {
    tests_run_again(None);
}

/// It never gets to its event loop, and its threads have files, too.
#[test]
fn files_are_known_at_once_and_of_threads() {
    let place = Place::new("threads", None);
    place.write("dep.js", "console.log('loops'); for (;;);");
    place.write("a.js", "console.log('up'); require('./dep.js');");
    let mut run = place.start(&["--watch", "a.js"]);
    run.until("up\n");
    // A change is noticed also if it comes before the file is watched.
    run.until("loops\n");
    place.write("dep.js", "");
    let after = format!("Restarting 'a.js'\nup\nCompleted running 'a.js'. {DONE}");
    assert_eq!(run.until(DONE), after);

    place.write("in.js", "console.log('in', 1);");
    place.write("worker.js", "require('./in.js');");
    place.write(
        "b.js",
        "new (require('worker_threads').Worker)(__dirname + '/worker.js');",
    );
    let mut run = place.start(&["--watch", "b.js"]);
    run.until(DONE);
    place.write("in.js", "console.log('in', 2);");
    let after = format!("Restarting 'b.js'\nin 2\nCompleted running 'b.js'. {DONE}");
    assert_eq!(run.until(DONE), after);
}

/// `NODE_OPTIONS` can say it, too. Programs that the script starts do not watch then.
#[test]
fn the_environment_can_ask_for_it() {
    let place = Place::new("variable", None);
    place.write(
        "a.js",
        "console.log(process.env.NODE_OPTIONS, process.env.BMUX_JS_WATCHED);
         console.log(String(require('child_process').execFileSync(process.execPath, ['b.js'])));",
    );
    place.write("b.js", "console.log('b');");
    let options = [("NODE_OPTIONS", "--no-warnings --watch")];
    let mut run = place.start_with(&["a.js"], &options);
    let said = format!("--no-warnings undefined\nb\n\nCompleted running 'a.js'. {DONE}");
    assert_eq!(run.until(DONE), said);
}

/// A restricted program needs to be allowed to start others, as in Node.
#[test]
fn a_restricted_program_stays_so() {
    let place = Place::new("restricted", None);
    let secret = Path::new("/etc/passwd");
    place.write(
        "a.js",
        &format!("try {{ require('fs').readFileSync({secret:?}); console.log('read'); }} catch (e) {{ console.log(e.code); }}"),
    );
    let arguments = [
        "--permission",
        "--allow-fs-read=.",
        "--allow-child-process",
        "--watch",
        "a.js",
    ];
    let mut run = place.start(&arguments);
    let said = format!("ERR_ACCESS_DENIED\nCompleted running 'a.js'. {DONE}");
    assert_eq!(run.until(DONE), said);
}

/// `bmux js --watch`: the program that is started again gets the options that are not about
/// watching, and is restricted by them.
#[test]
fn it_works_without_node() {
    let mut place = Place::new("own", None);
    place.program = PathBuf::from(OWN);
    place.write("dep.js", "exports.v = 1;");
    // Its name is a command, too.
    place.write(
        "run",
        "const told = (path) => { try { require('fs').readFileSync(path); return 'open'; } catch (e) { return e.code; } };
         let child = 'open';
         try { require('child_process').execFileSync('true'); } catch (e) { child = e.code; }
         console.log(require('./dep.js').v, process.argv.slice(2), process.execArgv);
         console.log(told('/etc/passwd'), child);",
    );
    let given = [
        "run",
        "--max-heap",
        "64",
        "--watch",
        "--permission",
        "--allow-fs-read=.",
        "--",
        "run",
        "--watch",
    ];
    let mut run = place.start(&given);
    let said = |v| {
        format!(
            "{v} [ '--watch' ] [ '--max-heap', '64', '--permission', '--allow-fs-read=.' ]\n\
             ERR_ACCESS_DENIED ERR_ACCESS_DENIED\nCompleted running 'run --watch'. {DONE}"
        )
    };
    assert_eq!(run.until(DONE), said(1));
    place.write("dep.js", "exports.v = 2;");
    let again = format!("Restarting 'run --watch'\n{}", said(2));
    assert_eq!(run.until(DONE), again);
    assert_eq!(run.ends_with("-INT"), Some(0));

    // The heap ends the program, not what watches it.
    place.write(
        "big.js",
        "const all = []; for (;;) all.push(new Array(1000).fill(all.length));",
    );
    let mut run = place.start(&["--max-heap=16", "--watch-path=dep.js", "big.js"]);
    let failed = format!("Failed running 'big.js'. {DONE}");
    assert_eq!(run.until(DONE), failed);
    place.write("dep.js", "");
    assert_eq!(run.until(DONE), format!("Restarting 'big.js'\n{failed}"));
}

/// A restricted script cannot have files watched that it may not read, and learn of them so.
#[test]
fn a_script_cannot_name_files() {
    let mut place = Place::new("names", None);
    place.program = PathBuf::from(OWN);
    place.write("dep.js", "");
    place.write(
        "a.js",
        "require('./dep.js');
         try { require('/etc/passwd'); } catch (e) { console.log(e.code); }
         import('/etc/passwd').catch((e) => console.log(e.code));
         process.send({ 'watch:require': ['/etc/passwd'], stamp: 'x', word: 'x' });",
    );
    let mut run = place.start(&["--permission", "--allow-fs-read=.", "--watch", "a.js"]);
    let said = format!("ERR_ACCESS_DENIED\nERR_ACCESS_DENIED\nCompleted running 'a.js'. {DONE}");
    assert_eq!(run.until(DONE), said);
    // It would have run again before this.
    place.write("dep.js", "1");
    assert_eq!(run.until(DONE), format!("Restarting 'a.js'\n{said}"));
    assert_eq!(run.unread, "");
}

#[test]
fn what_cannot_be_watched_says_so() {
    let place = Place::new("wrong", None);
    place.write("package.json", r#"{"scripts":{"dev":"node a.js"}}"#);
    place.write("a.js", "");
    for (arguments, expected) in [
        (
            &["run", "--watch", "dev"][..],
            "error: --watch cannot be used with a script of package.json, which may run any \
             programs. Give it to a file: `bmux js --watch … FILE`, or write it into the script: \
             `node --watch … FILE` is bmux js there, too\n",
        ),
        (
            &["--watch", "-e", "1"],
            "error: --watch and --watch-path need a file: `bmux js --watch FILE`\n",
        ),
        (
            &["run", "--watch-path", "x"],
            "error: --watch and --watch-path need a file: `bmux js --watch FILE`\n",
        ),
        (
            &["--watch-path=", "a.js"],
            "error: --watch-path needs a path\n",
        ),
        (
            &["--watch-preserve-output", "a.js"],
            "error: --watch-preserve-output needs --watch or --watch-path\n",
        ),
        (
            &["--watch", "--allow-net", "a.js"],
            "error: --allow-net needs --permission, which restricts the rest\n",
        ),
    ] {
        let output = Command::new(OWN)
            .args(arguments)
            .current_dir(place.dir.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stderr), expected);
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
    }
}
