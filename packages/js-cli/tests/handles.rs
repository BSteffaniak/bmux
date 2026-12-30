//! Sockets and servers that go from one program to another over the channel of `fork`.
//!
//! `handles_cases.txt` holds what all scripts begin with, and scripts, which are both ends, with
//! what Node 24 prints for them.
#![cfg(any(unix, windows))]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use bmux_test_tmp::FixtureDir;

const CASES: &str = include_str!("handles_cases.txt");
const OWN: &str = env!("CARGO_BIN_EXE_bmux-js");

/// A directory that is gone after the test.
struct Directory(FixtureDir);

impl Directory {
    fn new(name: &str) -> Self {
        let name = format!("bmux-js-handles-{name}-{}", std::process::id());
        Self(FixtureDir::create(&name).unwrap())
    }

    fn file(&self, code: &str) -> PathBuf {
        let path = self.0.path().join("case.js");
        let cases = CASES.replace("\r\n", "\n");
        let (tools, _) = cases.split_once("### ").unwrap();
        std::fs::write(&path, format!("{tools}{code}")).unwrap();
        path
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = self.0.remove();
    }
}

/// What `code` prints with `program`, errors last.
fn run(program: &Path, directory: &Directory, code: &str, args: &[&str]) -> String {
    let mut command = Command::new(program);
    command.arg(directory.file(code)).args(args);
    command
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .env("TMPDIR", bmux_test_tmp::root());
    let output = command.output().unwrap();
    let texts = [&output.stdout, &output.stderr].map(|text| String::from_utf8_lossy(text));
    texts.concat().replace("\r\n", "\n")
}

fn own(name: &str, code: &str) -> String {
    run(Path::new(OWN), &Directory::new(name), code, &[])
}

#[test]
fn they_arrive_as_in_node() {
    let directory = Directory::new("cases");
    let mut failed = String::new();
    for case in CASES.replace("\r\n", "\n").split("### ").skip(1) {
        let (name, rest) = case.split_once('\n').unwrap();
        // There they are pipes, which cannot go to others.
        if cfg!(windows) && name == "sockets at a path" {
            continue;
        }
        let (code, expected) = rest.split_once("---\n").unwrap();
        let found = run(Path::new(OWN), &directory, code, &[]);
        if found != expected {
            writeln!(failed, "{name}\nexpected:\n{expected}found:\n{found}").unwrap();
        }
    }
    assert!(failed.is_empty(), "{failed}");
}

/// Node loses what it read before it sent the socket. Here it goes along, whether nobody read it, or
/// only a part, or only a part of a character came.
#[test]
fn what_was_read_already_goes_along() {
    let code = r#"
        if (isParent) (async () => {
          const child = start(), server = await open({ pauseOnConnect: false });
          for (const [i, prepare] of [
            (socket) => {},
            (socket) => { socket.read(0); },
            (socket) => { socket.read(2); },
            (socket) => { socket.setEncoding("utf8"); },
          ].entries()) {
            const [client, socket] = await dial(server);
            socket.pause();
            client.write(Buffer.from([0x61, 0x62, 0x63, 0xc3]));
            while (socket.bytesRead < 4) await new Promise((done) => setTimeout(done, 5));
            prepare(socket);
            client.end(Buffer.from([0xa4, 0x21]));
            child.send(i, socket);
            log(await client.over, socket.readableLength);
          }
          child.disconnect();
          server.close();
        })();
        else process.on("message", (i, socket) => {
          const all = [];
          socket.on("data", (piece) => all.push(piece)).on("end", () => socket.end(`${i} ${Buffer.concat(all)} ${socket.bytesRead}`));
        });
    "#;
    let found = own("read", code);
    // The third read two of them itself.
    assert_eq!(found, "0 abcä! 6 0\n1 abcä! 6 0\n2 cä! 4 0\n3 abcä! 6 0\n");
}

/// Pieces that come while the socket goes, from clients that never pause: each byte arrives once.
#[test]
fn nothing_is_lost_while_it_goes() {
    let code = r#"
        if (isParent) (async () => {
          const child = start(), server = await open({ pauseOnConnect: false });
          const all = [];
          for (let i = 0; i < 30; i++) {
            const [client, socket] = await dial(server);
            let count = 0;
            const more = () => {
              if (count === 200) client.end();
              else client.write(`${count++},`, more);
            };
            more();
            // While it is read here, at another moment each time.
            socket.pause();
            socket.read(0);
            for (let j = i % 5; j > 0; j--) await new Promise(setImmediate);
            child.send("x", socket);
            all.push(client.over);
          }
          const expected = Array.from({ length: 200 }, (_, i) => `${i},`).join("");
          log((await Promise.all(all)).filter((text) => text === expected).length);
          child.disconnect();
          server.close();
        })();
        else process.on("message", (message, socket) => {
          const all = [];
          socket.on("data", (piece) => all.push(piece)).on("end", () => socket.end(Buffer.concat(all)));
        });
    "#;
    assert_eq!(own("while", code), "30\n");
}

/// What was written before comes first, also if it is more than the system has room for.
#[test]
fn what_was_written_before_is_sent_first() {
    let code = r#"
        const MANY = 20e6;
        if (isParent) (async () => {
          const child = start(), server = await open(), [client, socket] = await dial(server);
          for (let i = 0; i < 4; i++) socket.write("a".repeat(MANY / 4));
          child.send("x", socket);
          child.send("after");
          const text = await client.over;
          log(text.length === MANY + 5, text.slice(-6));
          child.disconnect();
          server.close();
        })();
        else process.on("message", (message, socket) => { if (socket) socket.end("child"); else say(message); });
    "#;
    let found = own("written", code);
    let mut lines: Vec<_> = found.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["   after", "true achild"]);
}

/// A program that may do less than the one that sends gets nothing that it could not open.
#[test]
fn a_restricted_program_gets_what_it_may_have() {
    let code = r#"
        if (isParent) (async () => {
          const server = await open();
          for (const more of [[], ["--allow-net"], ["--allow-listen"]]) {
            const child = fork(__filename, { execArgv: ["--permission", "--allow-fs-read=*", ...more], silent: true });
            const [client, socket] = await dial(server);
            // On Windows, a program that ends resets its connections.
            client.on("error", () => {});
            for (const one of [socket, server]) {
              child.send("x", one);
              log(more.join(), (await told(child, "message"))[0]);
            }
            child.disconnect();
            await told(child, "close");
            client.destroy();
          }
          server.close();
        })();
        else {
          // With the answer: the order of two streams is not certain.
          const all = [];
          process.on("warning", (warning) => all.push(warning.message.replace(/ in this restricted run.*/s, "").replace(/\d+/, "N")));
          process.on("message", (message, one) => { setImmediate(() => process.send([one ? one.constructor.name : "nothing", ...all.splice(0)].join(": "))); one?.on("error", log); });
          process.on("disconnect", () => process.exit());
        }
    "#;
    let found = own("access", code);
    let no_socket =
        "A net.Socket that came with a message was closed: The network may not be used\n";
    let no_server =
        "A net.Server that came with a message was closed: Port N may not be served on\n";
    let expected = [
        " nothing: ",
        no_socket,
        " nothing: ",
        no_server,
        "--allow-net Socket\n--allow-net nothing: ",
        no_server,
        // (A connection that a server took is one of its port.)
        "--allow-listen Socket\n--allow-listen Server\n",
    ];
    assert_eq!(found, expected.concat());
}

/// The other end may be Node. What it does not know of is not sent to it.
#[cfg(unix)]
#[test]
fn node_can_be_either_end() {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut places = std::env::split_paths(&path).map(|directory| directory.join("node"));
    let Some(node) = places.find(|file| file.is_file()) else {
        eprintln!("skipped: there is no Node");
        return;
    };
    let code = r#"
        if (isParent) (async () => {
          const child = fork(__filename, { execPath: process.argv[2], execArgv: [] });
          child.on("message", (text) => log("  ", text));
          const server = await open(), [client, socket] = await dial(server);
          client.write("hello");
          child.send("socket", socket);
          log(await client.over);
          child.send("server", server);
          await told(child, "message");
          const [other, taken] = await dial(server);
          other.write("early");
          if (process.versions.bmux) {
            taken.resume().pause();
            while (taken.bytesRead < 5) { taken.read(0); await new Promise((done) => setTimeout(done, 5)); }
            await new Promise((done) => child.send("late", taken, (error) => { log(error.code, taken._handle !== null, String(taken.read())); done(); }));
          }
          taken.end("here");
          log(await other.over);
          child.disconnect();
          server.close();
        })();
        else process.on("message", (message, one) => {
          if (message === "socket") one.on("data", (piece) => { one.end(`${piece} from ${process.versions.bmux ? "bmux" : "node"}`); });
          // (Closed first: as long as it listens, it could take the next connection.)
          else { const isOpen = one.listening; one.close(() => say(message, isOpen)); }
        });
    "#;
    let directory = Directory::new("node");
    let (own, other) = (Path::new(OWN), node.as_path());
    let there = |program: &Path, child: &Path| {
        let output = run(program, &directory, code, &[child.to_str().unwrap()]);
        assert!(!output.contains("Warning"), "{output}");
        output
    };
    assert_eq!(
        there(own, other),
        "hello from node\n   server true\nERR_INVALID_HANDLE_TYPE true early\nhere\n"
    );
    assert_eq!(there(other, own), "hello from bmux\n   server true\nhere\n");
}

/// Several programs take connections from one socket. Each answers at any time on those that it
/// has, also when nobody else connects any more: no program waits for a connection in a way that
/// stops the rest of it.
const HELD: &str = r#"
    const cluster = require("cluster");
    const { net: useNet, http: useHttp } = { net: require("net"), http: require("http") };
    const [IS_CLUSTER, IS_HTTP] = [HOW.startsWith("cluster"), HOW.endsWith("http")];
    const PROGRAMS = 4, ROUNDS = 150, MOST = 8;
    const make = () => IS_HTTP ? useHttp.createServer({ keepAliveTimeout: 0, requestTimeout: 0 }, (_, response) => response.end(`${process.pid}.`))
      : useNet.createServer((socket) => socket.on("data", () => socket.write(`${process.pid}.`)));
    async function first() {
      const programs = [];
      const server = IS_CLUSTER ? undefined : make();
      if (server) await new Promise((done) => server.listen(0, "127.0.0.1", done));
      let port = server?.address().port;
      for (let i = 0; i < PROGRAMS; i++) {
        const one = IS_CLUSTER ? cluster.fork().process : fork(__filename);
        const isReady = new Promise((done) => one.on("message", (message) => { if (message.port) done(message.port); }));
        if (server) one.send("take", server);
        port = await isReady;
        programs.push(one);
      }
      const ask = (socket) => new Promise((done, fail) => {
        let text = "";
        socket.on("error", fail).on("close", () => fail(new Error("closed"))).on("data", function hear(piece) {
          text += piece;
          if (!text.endsWith(".")) return;
          socket.removeAllListeners();
          done();
        });
        socket.write("GET / HTTP/1.1\r\nHost: a\r\n\r\n");
      });
      const held = [];
      let asked = 0;
      for (let round = 0; round < ROUNDS; round++) {
        held.push(await new Promise((done, fail) => { const socket = useNet.connect(port, "127.0.0.1", () => done(socket)).on("error", fail); }));
        await Promise.all(held.map(ask));
        asked += held.length;
        if (held.length === MOST) held.shift().destroy();
      }
      for (const socket of held) socket.destroy();
      console.log(asked);
      server?.close();
      for (const one of programs) one.disconnect();
      const codes = await Promise.all(programs.map((one) => new Promise((done) => one.on("exit", done))));
      console.log(codes.join());
    }
    function other() {
      if (IS_CLUSTER) {
        const server = make().listen(0, "127.0.0.1", () => process.send({ port: server.address().port }));
      }
      else process.once("message", (_, taken) => {
        taken.on("connection", (socket) => socket.on("data", () => socket.write(`${process.pid}.`)));
        process.once("disconnect", () => taken.close());
        process.send({ port: taken.address().port });
      });
    }
    if (process.send) other();
    else first();
"#;

#[test]
fn who_shares_a_socket_never_stands_still() {
    let directory = Directory::new("held");
    for how in ["cluster-net", "cluster-http", "send-net", "send-http"] {
        let code = format!("const HOW = '{how}';{HELD}");
        let output = run(Path::new(OWN), &directory, &code, &[]);
        assert_eq!(output, "1172\n0,0,0,0\n", "{how}");
    }
}
