//! Scripts that start others and talk to them.
//!
//! `fork_cases.txt` holds scripts, which are both ends, and what Node 24 prints for them.
#![cfg(unix)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use bmux_test_tmp::FixtureDir;

/// Before each case.
const TOOLS: &str =
    "const cp = require('child_process'), { fork } = cp, log = (...a) => console.log(...a);\n";
const OWN: &str = env!("CARGO_BIN_EXE_bmux-js");

/// A directory that is gone after the test.
struct Directory(FixtureDir);

impl Directory {
    fn new(name: &str) -> Self {
        let name = format!("bmux-js-{name}-{}", std::process::id());
        Self(FixtureDir::create(&name).unwrap())
    }

    fn file(&self, name: &str, code: &str) -> PathBuf {
        let path = self.0.path().join(name);
        std::fs::write(&path, format!("{TOOLS}{code}")).unwrap();
        path
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = self.0.remove();
    }
}

/// `program`, which runs scripts, for `file`.
fn script(program: &Path, file: &Path) -> Command {
    let mut command = Command::new(program);
    command.arg(file).stdin(Stdio::null());
    command
        .env("NO_COLOR", "1")
        .env("NODE_NO_WARNINGS", "1")
        .env("TMPDIR", bmux_test_tmp::root());
    command
}

fn own(file: &Path) -> Command {
    script(Path::new(OWN), file)
}

/// What it printed, errors last.
fn printed(output: &Output) -> String {
    let texts = [&output.stdout, &output.stderr].map(|text| String::from_utf8_lossy(text));
    texts.concat()
}

fn node() -> Option<PathBuf> {
    let found = std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join("node"))
        .find(|file| file.is_file());
    if found.is_none() {
        eprintln!("skipped: there is no Node");
    }
    found
}

#[test]
fn both_ends_do_what_node_does() {
    let directory = Directory::new("fork");
    let mut failed = String::new();
    for case in include_str!("fork_cases.txt").split("### ").skip(1) {
        let (name, rest) = case.split_once('\n').unwrap();
        let (code, expected) = rest.split_once("---\n").unwrap();
        let file = directory.file("case.js", code);
        let found = printed(&own(&file).output().unwrap());
        if found != expected {
            writeln!(failed, "{name}\nexpected:\n{expected}found:\n{found}").unwrap();
        }
    }
    assert!(failed.is_empty(), "{failed}");
}

/// Talks both ways, about all that JSON has and more than a socket holds.
const TALK: &str = r#"
if (process.send) {
  process.on("message", (m) => { process.send([m, process.release.name, typeof process.versions.bmux]); });
  process.on("disconnect", () => log("disconnected"));
} else {
  const c = fork(__filename, { execPath: process.argv[2], execArgv: [] });
  const all = [{ a: [1, null, "\u{1F600}\n"] }, "x".repeat(3e6), 5];
  c.on("message", ([m, name, bmux]) => { log(m.length ?? m, name, bmux); if (m === 5) c.disconnect(); });
  c.on("exit", (...a) => log("exit", ...a));
  for (const one of all) c.send(one);
}
"#;

#[test]
fn node_can_be_either_end() {
    let Some(node) = node() else { return };
    let directory = Directory::new("fork-node");
    let file = directory.file("talk.js", TALK);
    for (parent, child, bmux) in [
        (OWN.as_ref(), &*node, "undefined"),
        (&*node, OWN.as_ref(), "string"),
    ] {
        let output = script(parent, &file).arg(child).output().unwrap();
        let expected = format!(
            "{{ a: [ 1, null, '😀\\n' ] }} node {bmux}\n3000000 node {bmux}\n5 node {bmux}\n\
             disconnected\nexit 0 null\n"
        );
        assert_eq!(printed(&output), expected, "{}", parent.display());
    }
}

/// A socket cannot be taken here. The messages after it still arrive.
#[test]
fn a_socket_of_node_holds_nothing_up() {
    let Some(node) = node() else { return };
    let directory = Directory::new("fork-handle");
    let code = r#"
if (process.send) process.on("message", (m) => { log(m); process.disconnect(); });
else {
  const c = fork(__filename, { execPath: process.argv[2], execArgv: [] });
  const server = require("net").createServer().listen(0, "127.0.0.1", () => {
    c.send("server", server);
    c.send("after");
    server.close();
  });
}
"#;
    let file = directory.file("handle.js", code);
    let output = script(&node, &file).arg(OWN).output().unwrap();
    assert_eq!(printed(&output), "after\n");
}

/// Neither end waits for the other, nor keeps without a bound what that does not take.
#[test]
fn who_does_not_read_is_waited_for() {
    let directory = Directory::new("fork-bounds");
    let code = r#"
const part = "x".repeat(1 << 20), mb = () => Math.round(process.memoryUsage.rss() / 1e6);
if (process.argv[2] === "deaf") {
  // It says so, and then never reads.
  process.send("up");
  for (;;) ;
} else if (process.argv[2] === "loud") {
  let sent = 0, isFull = false;
  const next = () => { isFull = !process.send(part, () => { sent++; if (sent < 500) next(); }); };
  next();
  setInterval(() => { require("fs").writeFileSync(process.argv[3], `${sent}`); }, 50);
} else {
  const deaf = fork(__filename, ["deaf"]);
  const told = [];
  deaf.on("message", () => {
    const room = [];
    for (let i = 0; i < 40; i++) room.push(deaf.send(part, (error) => told.push(error)));
    log(room.every((one) => one === false), deaf.send(1));
    setTimeout(() => deaf.kill("SIGKILL"), 200);
  });
  deaf.on("close", (...a) => {
    setTimeout(() => {
      log("deaf", ...a, told.length, told.every((error) => error === null || error.code === "EPIPE"));
      const file = __filename + ".sent", before = mb();
      const loud = fork(__filename, ["loud", file]);
      // Nobody listens. After a while, nothing more is sent.
      let last = -1, same = 0;
      const timer = setInterval(() => {
        let sent = 0;
        try { sent = Number(require("fs").readFileSync(file, "utf8")); } catch {}
        same = sent === last && sent >= 10 ? same + 1 : 0;
        last = sent;
        if (same < 10) return;
        clearInterval(timer);
        log("loud", sent >= 10 && sent < 40, mb() - before < 150 || mb() - before);
        let heard = 0;
        loud.on("message", (m) => { if (m === part && ++heard === 60) loud.kill(); });
        loud.on("close", (...a) => log("loud", ...a, heard >= 60));
      }, 100);
    });
  });
}
"#;
    let file = directory.file("bounds.js", code);
    let output = own(&file).output().unwrap();
    assert_eq!(
        printed(&output),
        "true false\ndeaf null SIGKILL 40 true\nloud true true\nloud null SIGTERM true\n"
    );
}

/// What comes from a program can be anything.
#[test]
fn rubbish_ends_the_channel() {
    let directory = Directory::new("fork-rubbish");
    let code = r#"
const fs = require("fs");
const say = (what) => cp.spawn("sh", ["-c", `eval "exec 9>&$NODE_CHANNEL_FD"; ${what}`], { stdio: ["ignore", "inherit", "inherit", "ipc"] });
const cases = {
  rubbish: `printf '"good"\nrubbish\n"never"\n' >&9; exec sleep 20`,
  empty: `printf '\n' >&9; exec sleep 20`,
  half: `printf '"good"\n"ha' >&9; kill -9 $$`,
  bytes: `printf '"\\377\\000"\n' >&9; exec sleep 20`,
};
const next = ([name, ...rest]) => {
  if (!name) return;
  const c = say(cases[name]).on("message", (m) => log(name, m, c.connected));
  c.on("error", (e) => log(name, e.name, c.connected)).on("disconnect", () => { log(name, "disconnect"); c.kill("SIGKILL"); });
  c.on("close", (...a) => { log(name, ...a); next(rest); });
};
next(Object.keys(cases));
"#;
    let output = own(&directory.file("rubbish.js", code)).output().unwrap();
    assert_eq!(
        printed(&output),
        "rubbish good false\nrubbish SyntaxError false\nrubbish disconnect\nrubbish null SIGKILL\n\
         empty SyntaxError false\nempty disconnect\nempty null SIGKILL\n\
         half good true\nhalf disconnect\nhalf null SIGKILL\n\
         bytes SyntaxError false\nbytes disconnect\nbytes null SIGKILL\n"
    );
}

/// A message without an end is memory of the script, which has a bound.
#[test]
fn an_endless_message_has_a_bound() {
    let directory = Directory::new("fork-endless");
    let code = r#"
cp.spawn("sh", ["-c", `eval "exec 9>&$NODE_CHANNEL_FD"; exec yes x | tr -d '\n' >&9`], { stdio: ["ignore", "inherit", "ignore", "ipc"] })
  .on("message", () => log("never"));
"#;
    let file = directory.file("endless.js", code);
    let mut command = Command::new(OWN);
    let output = command
        .args(["--max-heap", "64", "--time-limit", "120"])
        .arg(&file)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let printed = printed(&output);
    assert!(printed.contains("memory"), "{printed}");
    assert_ne!(output.status.code(), Some(0));
}

/// A wrong number is told, and what it leads to stays the script's.
#[test]
fn a_wrong_channel_is_told_and_left_alone() {
    let directory = Directory::new("fork-wrong");
    let code = r#"
log(process.send, process.connected, process.env.NODE_CHANNEL_FD);
if (process.argv[2]) log(require("fs").readFileSync(`/dev/fd/${process.argv[2]}`, "utf8"));
"#;
    let file = directory.file("wrong.js", code);
    std::fs::write(directory.0.path().join("some.txt"), "some text").unwrap();
    for (number, script, why) in [
        ("abc", "exec \"$0\" \"$1\"", "cannot be"),
        ("1", "exec \"$0\" \"$1\"", "cannot be"),
        ("77", "exec \"$0\" \"$1\"", "is not open"),
        ("7", "exec \"$0\" \"$1\" 7 7<some.txt", "is no channel"),
    ] {
        let output = Command::new("sh")
            .args(["-c", script, OWN])
            .arg(&file)
            .current_dir(directory.0.path())
            .env("NODE_CHANNEL_FD", number)
            .output()
            .unwrap();
        let text = if number == "7" { "some text\n" } else { "" };
        let expected = format!(
            "undefined undefined undefined\n{text}bmux js: there is no channel to the program that \
             started this one: NODE_CHANNEL_FD is '{number}', which {why}\n"
        );
        assert_eq!(printed(&output), expected);
        assert!(output.status.success());
    }
}

/// `fork` passes on the options of this program, not code from its command line.
#[test]
fn options_go_on() {
    let directory = Directory::new("fork-options");
    let code = "let read; try { require('fs').readFileSync('/etc/hosts'); read = true; } catch (e) { read = e.code; }
                process.send([process.execArgv.slice(2), read, process.argv.slice(2)]);";
    let file = directory.file("child.js", code);
    let program = format!(
        "require('child_process').fork({:?}, ['a']).on('message', (m) => console.log(m))",
        file.to_string_lossy()
    );
    for code in [vec!["-e", &program], vec![&*format!("--eval={program}")]] {
        let output = Command::new(OWN)
            .args(["--max-heap", "64", "--permission", "--allow-child-process"])
            .args(code)
            .env("NODE_NO_WARNINGS", "1")
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert_eq!(
            printed(&output),
            "[\n  [ '--permission', '--allow-child-process' ],\n  'ERR_ACCESS_DENIED',\n  [ 'a' ]\n]\n"
        );
    }
}

/// Programs that start at the same time do not hold the channels of each other open.
#[test]
fn channels_do_not_leak_into_other_programs() {
    let directory = Directory::new("fork-leak");
    let code = r#"
if (process.send) {
  // What it starts does not get the channel, either.
  cp.spawn("sleep", ["30"], { detached: true, stdio: "ignore" }).on("spawn", function () { process.send(this.pid, () => process.exit()); });
} else {
  const start = Date.now(), sleeping = [];
  let open = 8;
  for (let i = 0; i < 8; i++) {
    sleeping.push(cp.spawn("sleep", ["30"], { stdio: "ignore" }).pid);
    fork(__filename).on("message", (pid) => sleeping.push(pid)).on("close", () => {
      if (--open > 0) return;
      log(sleeping.length, Date.now() - start < 20000);
      for (const pid of sleeping) process.kill(pid);
    });
  }
}
"#;
    let output = own(&directory.file("leak.js", code)).output().unwrap();
    assert_eq!(printed(&output), "16 true\n");
}
