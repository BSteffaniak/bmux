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

use bmux_pty::{PtyCommand, PtyEvent, PtyProcess, PtySize};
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
        // Of a script, it ends the rest, too.
        let id = self.child.id().to_string();
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = Command::new("kill").arg(id).status();
        }
        let last = Instant::now() + MOST;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < last {
            std::thread::sleep(Duration::from_millis(10));
        }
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

/// The programs of a script tell of their files wherever they are in it.
#[test]
fn a_script_of_a_package_runs_again() {
    let mut place = Place::new("package", None);
    place.program = PathBuf::from(OWN);
    place.write(
        "package.json",
        r#"{"scripts": {
            "dev": "node one.js && $npm_execpath run two",
            "two": "node two.js",
            "inner": "node --watch inner.js"
        }}"#,
    );
    place.write("one.js", "console.log('one', 1);");
    place.write(
        "two.js",
        "require('child_process').spawnSync('node', ['three.js', ...process.argv.slice(2)], { stdio: 'inherit' });",
    );
    place.write(
        "three.js",
        "console.log('three', require('./dep.js'), process.argv[2]);",
    );
    place.write("dep.js", "module.exports = 1;");
    let mut run = place.start(&["run", "--watch", "dev", "--", "x"]);
    let end = format!("Completed running 'dev -- x'. {DONE}");
    let first = run.until(DONE);
    assert!(
        first.contains("one 1\n") && first.contains("three 1 x\n"),
        "{first}"
    );
    assert!(first.ends_with(&end), "{first}");
    place.write("dep.js", "module.exports = 2;");
    let again = run.until(DONE);
    assert!(again.starts_with("Restarting 'dev -- x'\n"), "{again}");
    assert!(
        again.contains("one 1\n") && again.contains("three 2 x\n"),
        "{again}"
    );
    place.write("one.js", "console.log('one', 2); process.exit(3);");
    let failed = run.until(DONE);
    assert!(
        failed.contains("one 2\n") && !failed.contains("three"),
        "{failed}"
    );
    assert!(
        failed.ends_with(&format!("Failed running 'dev -- x'. {DONE}")),
        "{failed}"
    );
    place.write("one.js", "console.log('one', 3);");
    assert!(run.until(DONE).contains("three 2 x\n"));
    assert_eq!(run.unread, "");
    assert_eq!(run.ends_with("-INT"), Some(0));

    // One in the script that watches sees to its files itself.
    place.write("inner.js", "console.log('inner', require('./dep.js'));");
    let mut run = place.start(&["run", "--watch", "inner"]);
    assert!(
        run.until(DONE)
            .contains("inner 2\nCompleted running 'inner.js'")
    );
    place.write("dep.js", "module.exports = 3;");
    let again = format!("Restarting 'inner.js'\ninner 3\nCompleted running 'inner.js'. {DONE}");
    assert_eq!(run.until(DONE), again);
    assert_eq!(run.ends_with("-TERM"), Some(0));

    // Other programs do not tell of theirs.
    place.write("package.json", r#"{"scripts": {"cat": "cat text"}}"#);
    place.write("text", "first\n");
    let mut run = place.start(&["run", "--watch-path=text", "cat"]);
    assert!(run.until(DONE).contains("first\n"));
    place.write("text", "second\n");
    assert!(run.until(DONE).contains("second\n"));
    assert_eq!(run.ends_with("-INT"), Some(0));
}

fn is_running(id: &str) -> bool {
    let mut command = Command::new("kill");
    let command = command.args(["-0", id]).stderr(Stdio::null());
    command.status().unwrap().success()
}

/// All of it: what runs in the background, too, and what a shell left behind that ended first.
#[test]
fn the_whole_script_ends_before_it_runs_again() {
    let mut place = Place::new("group", None);
    place.program = PathBuf::from(OWN);
    place.write(
        "package.json",
        r#"{"scripts": {
            "serve": "node back.js & node front.js; echo never",
            "leave": "node back.js & node wait.js"
        }}"#,
    );
    let up = |name: &str| {
        format!(
            "require('./dep.js');
             process.on('SIGTERM', () => {{ console.log('{name} ends'); process.exit(); }});
             setInterval(() => {{}}, 1000);
             require('fs').writeFileSync('{name}.up', '');
             console.log('{name}', process.pid, 'up');"
        )
    };
    place.write("dep.js", "");
    place.write("back.js", &up("back"));
    place.write("front.js", &up("front"));
    // It ends, but not before the other is there.
    place.write(
        "wait.js",
        "require('./dep.js');
         const timer = setInterval(() => { if (require('fs').existsSync('back.up')) clearInterval(timer); }, 5);",
    );
    let ids = |text: &str| -> Vec<String> {
        let lines = text.lines().filter(|line| line.ends_with(" up"));
        let ids = lines.filter_map(|line| line.split(' ').nth(1));
        ids.map(str::to_string).collect()
    };
    let mut run = place.start(&["run", "--watch", "serve"]);
    let mut said = run.until(" up\n") + &run.until(" up\n");
    let mut all = Vec::new();
    for _ in 0..2 {
        let running = ids(&said);
        assert_eq!(running.len(), 2, "{said}");
        place.write("dep.js", &"/".repeat(2 + all.len()));
        said = run.until(" up\n") + &run.until(" up\n");
        assert!(
            said.contains("back ends") && said.contains("front ends"),
            "{said}"
        );
        assert!(!said.contains("\nnever"), "{said}");
        assert!(!running.iter().any(|id| is_running(id)), "{said}");
        all.extend(running);
    }
    let running = ids(&said);
    run.ends_with("-TERM");
    assert!(!running.iter().any(|id| is_running(id)));

    std::fs::remove_file(place.dir.path().join("back.up")).unwrap();
    let mut run = place.start(&["run", "--watch", "leave"]);
    let running = ids(&run.until(DONE));
    assert!(running.len() == 1 && is_running(&running[0]));
    place.write("dep.js", "// more");
    let said = run.until(DONE);
    assert!(said.contains("back ends"), "{said}");
    assert!(!is_running(&running[0]));
    let running = ids(&said);
    run.ends_with("-INT");
    assert!(!running.iter().any(|id| is_running(id)));
}

/// Who is there of a script that is watched, which tells who was stopped if a test hangs.
fn processes() -> String {
    let all = Command::new("ps")
        .args(["-ax", "-o", "pid,ppid,pgid,tpgid,stat,command"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    let is_ours = |line: &&str| ["PGID", "a.js", OWN].iter().any(|part| line.contains(part));
    let lines: Vec<_> = all.lines().filter(is_ours).collect();
    lines.join("\n")
}

/// What a terminal shows up to `end`.
fn shown(child: &mut PtyProcess, out: &mut String, end: &str) -> String {
    let last = Instant::now() + MOST;
    loop {
        if let Some(at) = out.find(end) {
            let rest = out.split_off(at + end.len());
            return std::mem::replace(out, rest);
        }
        match child.next_event_timeout(last.saturating_duration_since(Instant::now())) {
            Some(PtyEvent::Output(bytes)) => *out += &String::from_utf8_lossy(&bytes),
            other => panic!("{other:?}, no {end:?}: {out:?}\n{}", processes()),
        }
    }
}

fn type_in(child: &mut PtyProcess, keys: &'static [u8]) {
    child.writer().unwrap().write(keys.to_vec()).unwrap();
}

/// The script has the terminal, also after a restart, and after a person stopped it for a while.
#[test]
fn a_watched_script_has_the_terminal() {
    let place = Place::new("terminal", None);
    place.write("package.json", r#"{"scripts": {"dev": "node a.js"}}"#);
    place.write("dep.js", "module.exports = 1;");
    place.write(
        "a.js",
        "process.on('SIGINT', () => { console.log('graceful'); process.exit(0); });
         process.stdin.on('data', (line) => console.log('heard', String(line).trim(), require('./dep.js')));
         console.log('ready', require('./dep.js'));",
    );
    // As a person has it. (Of others, not all notice that a job stopped: the one of macOS waits for
    // its end.)
    let command = PtyCommand::new("/bin/sh")
        .args([
            "-ic",
            "set -m; \"$0\" run --watch dev; echo stopped; read line; fg; echo \"over $?\"",
            OWN,
        ])
        .env("HOME", place.dir.path())
        .env("NO_COLOR", "1")
        // The file that such a shell reads first.
        .env_remove("ENV")
        .current_dir(place.dir.path());
    let mut child = command.spawn(PtySize::new(80, 24)).unwrap();
    let mut out = String::new();
    shown(&mut child, &mut out, "ready 1\r\n");
    type_in(&mut child, b"a\r");
    shown(&mut child, &mut out, "heard a 1\r\n");
    place.write("dep.js", "module.exports = 2;");
    shown(&mut child, &mut out, "ready 2\r\n");
    type_in(&mut child, b"b\r");
    shown(&mut child, &mut out, "heard b 2\r\n");
    type_in(&mut child, b"\x1a");
    shown(&mut child, &mut out, "stopped\r\n");
    type_in(&mut child, b"go\r");
    shown(&mut child, &mut out, "run --watch dev");
    type_in(&mut child, b"c\r");
    shown(&mut child, &mut out, "heard c 2\r\n");
    // It ends well by itself, and still nothing waits for changes.
    type_in(&mut child, b"\x03");
    let end = shown(&mut child, &mut out, "over 130\r\n");
    assert!(end.contains("graceful\r\n"), "{end}");
    assert!(!end.contains("Waiting for file changes"), "{end}");
}

#[test]
fn what_cannot_be_watched_says_so() {
    let place = Place::new("wrong", None);
    place.write("package.json", r#"{"scripts":{"dev":"node a.js"}}"#);
    place.write("a.js", "");
    for (arguments, expected) in [
        (
            &["run", "--watch", "--installed-node", "dev"][..],
            "error: --watch needs `bmux js` as the `node` of the script: the installed one does not \
             tell which files it loads. --watch-path=PATH names them, and --no-installed-node runs \
             `bmux js`\n",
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
