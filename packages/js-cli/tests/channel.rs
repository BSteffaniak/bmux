//! Scripts that start others and talk to them, on every system. (`fork.rs` has more, for Unix.)
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::process::{Command, Stdio};

use bmux_test_tmp::FixtureDir;

/// Before each script.
const TOOLS: &str =
    "const cp = require('child_process'), { fork } = cp, log = (...a) => console.log(...a);\n";

/// Runs `script`, which starts itself.
fn check(name: &str, script: &str, expected: &str) {
    let name = format!("bmux-js-channel-{name}-{}", std::process::id());
    let directory = FixtureDir::create(&name).unwrap();
    let file = directory.path().join("main.js");
    std::fs::write(&file, format!("{TOOLS}{script}")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .args(["--time-limit", "60"])
        .arg(&file)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let printed = [&output.stdout, &output.stderr].map(|text| String::from_utf8_lossy(text));
    assert_eq!(printed.concat(), expected);
    directory.remove().unwrap();
}

#[test]
fn messages_go_both_ways() {
    check(
        "both",
        r#"
if (process.send) process.on("message", (m) => process.send(m));
else {
  const next = ([serialization, ...rest]) => {
    if (!serialization) return;
    const c = fork(__filename, { serialization });
    const all = [1, "text \u{1F600}\n", { a: [null, { b: 1 }] }, "x".repeat(3000000)];
    if (serialization === "advanced") all.push(new Map([[1, new Date(5)]]), Buffer.from("bytes"));
    let count = 0;
    c.on("message", (m) => {
      log(serialization, m.length > 100 ? m.length : m);
      if (++count === all.length) c.disconnect();
    });
    c.on("disconnect", () => log("disconnect", c.connected)).on("exit", (...a) => log("exit", ...a));
    c.on("close", (...a) => { log("close", ...a); next(rest); });
    for (const one of all) c.send(one);
  };
  next(["json", "advanced"]);
}
"#,
        "json 1\njson text \u{1F600}\n\njson { a: [ null, { b: 1 } ] }\njson 3000000\n\
         disconnect false\nexit 0 null\nclose 0 null\n\
         advanced 1\nadvanced text \u{1F600}\n\nadvanced { a: [ null, { b: 1 } ] }\n\
         advanced 3000000\nadvanced Map(1) { 1 => 1970-01-01T00:00:00.005Z }\n\
         advanced <Buffer 62 79 74 65 73>\ndisconnect false\nexit 0 null\nclose 0 null\n",
    );
}

#[test]
fn either_end_can_leave() {
    check(
        "leave",
        r#"
const what = process.argv[2];
if (what === "leaves") { process.send("bye"); process.disconnect(); log(process.connected); }
else if (what === "exits") process.send("last", () => process.exit(3));
else if (what === "ends") process.once("message", (m) => process.send(m + 1));
else {
  const next = ([what, ...rest]) => {
    if (!what) return;
    const c = fork(__filename, [what]);
    const heard = [];
    c.on("message", (m) => heard.push(m)).on("disconnect", () => heard.push("disconnect"));
    c.on("exit", (code) => heard.push(code)).on("close", () => { log(what, heard.sort().join()); next(rest); });
    if (what === "ends") c.send(1);
  };
  next(["leaves", "exits", "ends"]);
}
"#,
        "false\nleaves 0,bye,disconnect\nexits 3,disconnect,last\nends 0,2,disconnect\n",
    );
}

/// Neither a program that sends nothing and lives on, nor one that does not even hear that the
/// channel was closed.
#[test]
fn nothing_waits_for_a_quiet_program() {
    check(
        "quiet",
        r#"
// These two live until who started them is known to be over.
const what = process.argv[2], isOver = () => require("fs").existsSync(what.replace("-", "") + ".over");
if (what === "quiet") {
  const timer = setInterval(() => {
    if (process.connected || !isOver()) return;
    clearInterval(timer);
    log(what, "ends");
  }, 20);
} else if (what === "deaf") { while (!isOver()); log(what, "ends"); }
else if (what) {
  const c = fork(__filename, [what.slice(1)]);
  c.on("disconnect", () => log("disconnect", c.connected));
  setTimeout(() => { c.disconnect(); c.unref(); }, 300);
  process.on("exit", () => log(what, "is over"));
} else {
  const next = ([what, ...rest]) => {
    if (!what) return;
    let text = "";
    const c = cp.spawn(process.execPath, [__filename, what], { stdio: ["ignore", "pipe", "inherit"], cwd: __dirname });
    c.stdout.on("data", (data) => { text += data; });
    c.on("exit", (code) => { log(code); require("fs").writeFileSync(require("path").join(__dirname, what.slice(1) + ".over"), ""); });
    c.on("close", () => { log(text); next(rest); });
  };
  next(["-quiet", "-deaf"]);
}
"#,
        "0\ndisconnect false\n-quiet is over\nquiet ends\n\n\
         0\ndisconnect false\n-deaf is over\ndeaf ends\n\n",
    );
}

/// Those that are started at the same moment do not keep each other's channels open.
#[test]
fn many_programs_have_channels_of_their_own() {
    check(
        "many",
        r#"
if (process.send) process.on("message", (m) => { process.send(m * 2); process.disconnect(); });
else {
  let sum = 0, open = 8;
  for (let i = 1; i <= 8; i++) {
    const c = i % 2 ? fork(__filename) : cp.spawn(process.execPath, [__filename], { stdio: ["ignore", "inherit", "inherit", "ipc"] });
    c.on("message", (m) => { sum += m; }).on("close", () => { if (--open === 0) log(sum); });
    c.send(i);
  }
}
"#,
        "72\n",
    );
}

#[cfg(windows)]
#[test]
fn other_programs_have_no_channel() {
    check(
        "others",
        r#"
try { fork(__filename, { execPath: "node.exe" }); } catch (error) { log(error.code, error.message); }
"#,
        "ERR_METHOD_NOT_IMPLEMENTED Node's child_process.fork() of other programs than bmux js on \
         Windows is not available in bmux js\n",
    );
}
