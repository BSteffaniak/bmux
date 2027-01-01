//! `cluster`: programs that share their ports.
//!
//! `cluster_cases.txt` holds what all scripts begin with, and scripts, which are the primary program
//! and its workers, with what Node 24 prints for them.
#![cfg(any(unix, windows))]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use bmux_test_tmp::FixtureDir;

const CASES: &str = include_str!("cluster_cases.txt");

/// A directory that is gone after the test.
struct Directory(FixtureDir);

impl Directory {
    fn new(name: &str) -> Self {
        let name = format!("bmux-js-cluster-{name}-{}", std::process::id());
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

/// What `code` prints, errors last.
fn run(directory: &Directory, args: &[&str], code: &str) -> String {
    run_by("", directory, args, code)
}

/// The same with this policy.
fn run_by(policy: &str, directory: &Directory, args: &[&str], code: &str) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bmux-js"));
    command.args(args).arg(directory.file(code));
    command
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .env("NODE_NO_WARNINGS", "1")
        .env("NODE_CLUSTER_SCHED_POLICY", policy)
        .env("TMPDIR", bmux_test_tmp::root());
    let output = command.output().unwrap();
    let texts = [&output.stdout, &output.stderr].map(|text| String::from_utf8_lossy(text));
    texts.concat().replace("\r\n", "\n")
}

#[test]
fn workers_do_what_those_of_node_do() {
    let directory = Directory::new("cases");
    let mut failed = String::new();
    for case in CASES.replace("\r\n", "\n").split("### ").skip(1) {
        let (name, rest) = case.split_once('\n').unwrap();
        // The system there does not send signals, but ends programs.
        if cfg!(windows) && name == "how workers end" {
            continue;
        }
        let (code, expected) = rest.split_once("---\n").unwrap();
        let found = run(&directory, &[], code);
        if found != expected {
            writeln!(failed, "{name}\nexpected:\n{expected}found:\n{found}").unwrap();
        }
    }
    assert!(failed.is_empty(), "{failed}");
}

/// Clients ask all the time, each over a connection of its own, while workers end and others start:
/// each gets its answer, and all the workers of the beginning answer some.
///
/// Who has answered more works longer on each request. So all are asked, also where the system gives
/// a connection to the one that waited last, as Windows does.
const LOAD: &str = r#"
if (isPrimary) {
  const HOW = process.argv[2], WORKERS = 4, CLIENTS = 24, ROUNDS = 6;
  const answers = new Map(), errors = [], early = new Set();
  let port, isOver = false, asked = 0;
  const start = async () => {
    const one = cluster.fork({ HOW });
    // All ask for port 0, and get the same one.
    const [address] = await told(one, "listening");
    port ??= address.port;
    if (address.port !== port) errors.push(`port ${address.port}`);
    return one;
  };
  const ask = () => new Promise((done) => {
    let text = "";
    const failed = (error) => { errors.push(error.code ?? error.message); done(); };
    const heard = (piece) => { text += piece; };
    const ended = () => {
      if (!/^\d+$/.test(text)) errors.push(`answer '${text}'`);
      answers.set(text, (answers.get(text) ?? 0) + 1);
      done();
    };
    if (HOW === "net") net.connect(port, "127.0.0.1").setEncoding("utf8").on("data", heard).on("end", ended).on("error", failed);
    else http.get({ port, host: "127.0.0.1", agent: false }, (response) => response.setEncoding("utf8").on("data", heard).on("end", ended).on("error", failed)).on("error", failed);
  });
  (async () => {
    const workers = [];
    while (workers.length < WORKERS) workers.push(await start());
    const clients = Array.from({ length: CLIENTS }, async () => {
      while (!isOver) {
        asked++;
        await ask();
      }
    });
    const first = workers.map((one) => `${one.id}`);
    while (!first.every((id) => answers.has(id))) await new Promise((done) => { setTimeout(done, 5); });
    for (let i = 0; i < ROUNDS; i++) {
      const next = await start(), old = workers.shift();
      workers.push(next);
      old.disconnect();
      const [code] = await told(old, "exit");
      if (code !== 0) errors.push(`exit ${code}`);
      while (!answers.has(`${next.id}`)) await new Promise((done) => { setTimeout(done, 5); });
    }
    isOver = true;
    await Promise.all(clients);
    const count = [...answers.values()].reduce((all, one) => all + one, 0);
    log(answers.size, count === asked, errors);
    cluster.disconnect();
  })();
} else {
  let answered = 0;
  const work = () => { const end = Date.now() + Math.min(++answered, 100); while (Date.now() < end); };
  if (process.env.HOW === "net") net.createServer((client) => { work(); client.end(`${worker.id}`); }).listen(0, "127.0.0.1");
  else http.createServer((request, response) => { work(); response.end(`${worker.id}`); }).listen(0, "127.0.0.1");
}
"#;

#[test]
fn no_connection_is_lost_while_workers_change() {
    for how in ["net", "http"] {
        let directory = Directory::new(how);
        let code = LOAD.replace("process.argv[2]", &format!("'{how}'"));
        assert_eq!(run(&directory, &[], &code), "10 true []\n", "{how}");
    }
}

/// Unlike in Node, workers take connections by themselves unless somebody asks for turns.
#[test]
fn who_asks_for_turns_gets_them() {
    let directory = Directory::new("policy");
    let code = "log(cluster.schedulingPolicy);";
    for (policy, number) in [("", "1\n"), ("none", "1\n"), ("rr", "2\n")] {
        assert_eq!(run_by(policy, &directory, &[], code), number, "{policy}");
    }
}

/// A worker that has no time gets no more connections, and what it did not take is not lost with
/// it.
#[test]
fn a_connection_goes_to_who_has_time() {
    let directory = Directory::new("turns");
    let code = r#"
if (isPrimary) (async () => {
  const [first, second] = [cluster.fork(), cluster.fork()];
  const [[{ port }]] = await Promise.all([told(first, "listening"), told(second, "listening")]);
  first.send("work");
  await told(first, "message");
  let done = 0;
  const all = Array.from({ length: 6 }, () => get(port).then((text) => {
    if (++done === 5) first.process.kill("SIGKILL");
    return text;
  }));
  log(await Promise.all(all));
  second.disconnect();
})();
else {
  net.createServer((client) => client.end(String(worker.id))).listen(0, "127.0.0.1");
  process.on("message", () => { process.send("works", () => { for (;;); }); });
}
"#;
    let found = run_by("rr", &directory, &[], code);
    assert_eq!(found, "[ '2', '2', '2', '2', '2', '2' ]\n");
}

#[test]
fn no_connection_is_lost_while_workers_take_turns() {
    for how in ["net", "http"] {
        let directory = Directory::new(&format!("turns-{how}"));
        let code = LOAD.replace("process.argv[2]", &format!("'{how}'"));
        assert_eq!(
            run_by("rr", &directory, &[], &code),
            "10 true []\n",
            "{how}"
        );
    }
}

/// The worker is restricted as the primary program is, and neither listens where it may not.
#[test]
fn a_restricted_run_listens_where_it_may() {
    let directory = Directory::new("access");
    let code = "
        if (isPrimary) {
          cluster.on('listening', () => log('listens'));
          cluster.fork().on('message', (message) => log(...message));
        } else {
          net.createServer().on('error', (error) => {
            process.send([error.code, error.permission]);
            process.disconnect();
          }).listen(0, '127.0.0.1');
        }
    ";
    let args = ["--permission", "--allow-fs-read=*", "--allow-child-process"];
    assert_eq!(run(&directory, &args, code), "ERR_ACCESS_DENIED Listen\n");
}

/// Two workers at a path, whose file goes with the last of them.
#[cfg(unix)]
#[test]
fn workers_share_a_path() {
    let directory = Directory::new("path");
    let code = r#"
        const path = `${__dirname}/s`;
        if (isPrimary) {
          (async () => {
            const [one, two] = [cluster.fork(), cluster.fork()];
            await Promise.all([one, two].map((it) => told(it, "listening").then(([address]) => log(address.addressType, address.address === path))));
            one.disconnect();
            await told(one, "exit");
            net.connect(path).setEncoding("utf8").on("data", async (text) => {
              log(text);
              two.disconnect();
              await told(two, "exit");
              log(fs.existsSync(path));
            });
          })();
        } else net.createServer((client) => client.end(`${worker.id}`)).listen(path);
    "#;
    assert_eq!(run(&directory, &[], code), "-1 true\n-1 true\n2\nfalse\n");
}

/// A worker cannot have the primary program open ports without end.
#[test]
fn a_worker_has_only_so_many_ports() {
    let directory = Directory::new("most");
    let code = "
        if (isPrimary) {
          cluster.fork().on('message', (message) => log(message));
          return;
        }
        let count = 0;
        const more = () => net.createServer().on('error', (error) => {
          process.send(['EMFILE'].includes(error.code) && count <= 1024 ? 'no more' : `${error.code} ${count}`);
          process.disconnect();
        }).listen(0, '127.0.0.1', () => { count++; more(); });
        more();
    ";
    assert_eq!(run(&directory, &[], code), "no more\n");
}

/// Sockets of `dgram` are the worker's own, and do not hold it up when it leaves.
#[test]
fn a_worker_that_leaves_closes_its_sockets() {
    let directory = Directory::new("datagrams");
    let code = "
        if (isPrimary) {
          const one = cluster.fork();
          one.on('message', () => one.disconnect());
          one.on('exit', (code) => log('exit', code));
        } else {
          const socket = require('dgram').createSocket('udp4');
          socket.on('close', () => log('closed'));
          socket.bind(0, '127.0.0.1', () => process.send(1));
        }
    ";
    assert_eq!(run(&directory, &[], code), "closed\nexit 0\n");
}
