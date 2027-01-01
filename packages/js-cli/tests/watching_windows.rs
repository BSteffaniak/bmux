//! `--watch` on Windows, where a script of a package is a job of the system.
//! (`watching.rs` has the rest.)
#![cfg(windows)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::io::Read as _;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use bmux_pty::{PtyCommand, PtyEvent, PtySize};
use bmux_test_tmp::FixtureDir;

const OWN: &str = env!("CARGO_BIN_EXE_bmux-js");
/// Nothing takes that long, not even on a busy machine.
const MOST: Duration = Duration::from_secs(60);
const DONE: &str = "Waiting for file changes before restarting...\n";

struct Place(FixtureDir);

impl Place {
    fn new(name: &str) -> Self {
        let name = format!("js-watching-{}-{name}", std::process::id());
        Self(FixtureDir::create(&name).unwrap())
    }

    /// In one step: nobody finds half of it.
    fn write(&self, name: &str, text: &str) {
        let part = self.0.path().join("part");
        std::fs::write(&part, text).unwrap();
        std::fs::rename(part, self.0.path().join(name)).unwrap();
    }

    fn start(&self, arguments: &[&str]) -> Run {
        self.start_as(OWN.as_ref(), arguments)
    }

    fn start_as(&self, program: &std::path::Path, arguments: &[&str]) -> Run {
        let mut child = Command::new(program)
            .args(arguments)
            .current_dir(self.0.path())
            .env("LOCALAPPDATA", self.0.path())
            .env("APPDATA", self.0.path())
            .env("USERPROFILE", self.0.path())
            .env("NO_COLOR", "1")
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

impl Drop for Place {
    fn drop(&mut self) {
        let _ = self.0.remove();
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
                return said.replace("Waiting for graceful termination...\n", "");
            }
            let left = last.saturating_duration_since(Instant::now());
            let Ok(piece) = self.pieces.recv_timeout(left) else {
                panic!("no {end:?} in {:?}", self.unread);
            };
            let piece = String::from_utf8_lossy(&piece).replace('\r', "");
            self.unread.push_str(&piece);
        }
    }

    /// Ends what watches, and nothing else.
    fn end(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn is_running(id: &str) -> bool {
    let code = format!("try {{ process.kill({id}, 0); }} catch {{ process.exit(1); }}");
    let mut command = Command::new(OWN);
    command.args(["-e", &code]).status().unwrap().success()
}

fn ends(id: &str) {
    let last = Instant::now() + MOST;
    while is_running(id) {
        assert!(Instant::now() < last, "{id} goes on");
    }
}

/// The numbers of the programs that said they are up.
fn ids(text: &str) -> Vec<String> {
    let lines = text.lines().filter(|line| line.ends_with(" up"));
    let ids = lines.filter_map(|line| line.split(' ').nth(1));
    ids.map(str::to_string).collect()
}

#[test]
fn a_program_runs_again_when_its_files_change() {
    let place = Place::new("again");
    place.write("Dep.js", "exports.v = 1;");
    place.write("other.js", "");
    place.write(
        "a.js",
        "console.log('up', require('./dep.js').v); setInterval(() => {}, 1000);",
    );
    let mut run = place.start(&["--watch", "a.js", "x"]);
    assert_eq!(run.until("up 1\n"), "up 1\n");
    place.write("other.js", "1");
    place.write("Dep.js", "exports.v = 2;");
    assert_eq!(run.until("up 2\n"), "Restarting 'a.js x'\nup 2\n");
    place.write("Dep.js", "process.exit(3);");
    let failed = format!("Restarting 'a.js x'\nFailed running 'a.js x'. {DONE}");
    assert_eq!(run.until(DONE), failed);
    place.write("a.js", "console.log('last');");
    let done = format!("Restarting 'a.js x'\nlast\nCompleted running 'a.js x'. {DONE}");
    assert_eq!(run.until(DONE), done);
    assert_eq!(run.unread, "");
}

#[test]
fn tests_run_again_when_their_files_change() {
    let place = Place::new("tests");
    place.write("dep.js", "exports.v = 1;");
    place.write(
        "a.test.js",
        "require('node:test').test('a' + require('./dep.js').v, () => {});",
    );
    place.write("b.test.js", "require('node:test').test('b', () => {});");
    // By that name it takes the options of Node.
    let node = place.0.path().join("node.exe");
    std::fs::copy(OWN, &node).unwrap();
    let mut run = place.start_as(&node, &["--test", "--watch", "--test-reporter=tap"]);
    let end = "# duration_ms";
    let names = |text: &str| {
        text.lines()
            .filter_map(|line| line.split_once("ok ").map(|(_, name)| name.to_string()))
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&run.until(end)), ["1 - a1", "2 - b"]);
    place.write("dep.js", "exports.v = 2;");
    assert_eq!(names(&run.until(end)), ["1 - a2"]);
}

/// All of it, also what a shell left behind that ended first, and also when what watches it is
/// killed.
#[test]
fn a_script_of_a_package_ends_before_it_runs_again() {
    let place = Place::new("package");
    place.write(
        "package.json",
        r#"{"scripts": {
            "serve": "node outer.js && echo never",
            "leave": "start /b node back.js & node wait.js"
        }}"#,
    );
    let up = |name: &str| {
        format!(
            "require('./dep.js'); setInterval(() => {{}}, 1000);
             console.log('{name}', process.pid, 'up');
             require('fs').writeFileSync('{name}.up', '');"
        )
    };
    place.write("dep.js", "");
    place.write("back.js", &up("back"));
    let outer = "require('child_process').spawn('node', ['back.js'], { stdio: 'inherit' });";
    place.write("outer.js", &(outer.to_string() + &up("outer")));
    place.write(
        "wait.js",
        "const timer = setInterval(() => { if (require('fs').existsSync('back.up')) clearInterval(timer); }, 5);",
    );
    let mut run = place.start(&["run", "--watch", "serve"]);
    let mut said = run.until(" up\n") + &run.until(" up\n");
    for text in ["/", "//"] {
        let running = ids(&said);
        assert_eq!(running.len(), 2, "{said}");
        place.write("dep.js", &format!("//{text}"));
        said = run.until(" up\n") + &run.until(" up\n");
        assert!(said.contains("Restarting 'serve'\n"), "{said}");
        assert!(!said.contains("\nnever"), "{said}");
        assert!(!running.iter().any(|id| is_running(id)), "{said}");
    }
    run.end();
    for id in ids(&said) {
        ends(&id);
    }

    // (The script ends once it is there, so that it may not be there from before.)
    let back = place.0.path().join("back.up");
    std::fs::remove_file(&back).unwrap();
    let mut run = place.start(&["run", "--watch", "leave"]);
    let said = run.until(DONE);
    let running = ids(&said);
    assert!(running.len() == 1 && is_running(&running[0]), "{said}");
    std::fs::remove_file(&back).unwrap();
    place.write("dep.js", "// more");
    let said = run.until(DONE);
    let running_now = ids(&said);
    assert!(running_now.len() == 1 && !is_running(&running[0]), "{said}");
    run.end();
    ends(&running_now[0]);
}

/// All of the console hear Ctrl-C. The script ends as it wants, and nothing waits for changes.
#[test]
fn after_ctrl_c_a_script_ends_by_itself() {
    let place = Place::new("console");
    place.write("package.json", r#"{"scripts": {"dev": "node a.js"}}"#);
    place.write(
        "a.js",
        "process.on('SIGINT', () => setTimeout(() => { console.log('graceful'); process.exit(0); }, 300));
         setInterval(() => {}, 1000);
         console.log('ready');",
    );
    let command = PtyCommand::new(OWN)
        .args(["run", "--watch", "dev"])
        .env("LOCALAPPDATA", place.0.path())
        .env("APPDATA", place.0.path())
        .env("USERPROFILE", place.0.path())
        .env("NO_COLOR", "1")
        .current_dir(place.0.path());
    // Programs inherit that they do not hear Ctrl-C, as what is started over SSH does not.
    // SAFETY: It only changes this for the process.
    let is_heard = unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0) };
    assert_ne!(is_heard, 0);
    let mut child = command.spawn(PtySize::new(80, 24)).unwrap();
    let last = Instant::now() + MOST;
    let (mut out, mut is_pressed) = (String::new(), false);
    let exit = loop {
        match child.next_event_timeout(last.saturating_duration_since(Instant::now())) {
            Some(PtyEvent::Output(bytes)) => out += &String::from_utf8_lossy(&bytes),
            Some(PtyEvent::Exited(exit)) => break exit,
            other => panic!("{other:?}: {out:?}"),
        }
        if !is_pressed && out.contains("ready") {
            is_pressed = true;
            child.writer().unwrap().write(b"\x03".to_vec()).unwrap();
        }
    };
    assert_eq!(exit.code(), Some(130), "{out:?}");
    assert!(out.contains("graceful"), "{out:?}");
    assert!(!out.contains("Waiting for file changes"), "{out:?}");
}
