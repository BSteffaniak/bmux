//! Scripts on threads: `worker_threads`.
//!
//! `workers_cases.txt` holds scripts, and what Node 24 prints for them. Before the first is what all
//! begin with.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};

use bmux_test_tmp::FixtureDir;

/// A directory that is gone after the test.
struct Directory(FixtureDir);

impl Directory {
    fn new(name: &str) -> Self {
        let name = format!("bmux-js-{name}-{}", std::process::id());
        Self(FixtureDir::create(&name).unwrap())
    }

    fn file(&self, name: &str, code: &str) -> PathBuf {
        let path = self.0.path().join(name);
        std::fs::write(&path, code).unwrap();
        path
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = self.0.remove();
    }
}

fn tools() -> String {
    let all = include_str!("workers_cases.txt").replace("\r\n", "\n");
    all.split_once("### ").unwrap().0.to_string()
}

/// What code printed, errors last, with `options` and the tools before it, and its exit code.
fn run(options: &[&str], code: &str) -> (String, Option<i32>) {
    let code = format!("{}{code}", tools());
    let output = Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .args(options)
        .args(["-e", &code])
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .env("TMPDIR", bmux_test_tmp::root())
        .output()
        .unwrap();
    let texts = [&output.stdout, &output.stderr].map(|text| String::from_utf8_lossy(text));
    (texts.concat(), output.status.code())
}

#[track_caller]
fn check(code: &str, expected: &str) {
    assert_eq!(run(&[], code), (expected.to_string(), Some(0)));
}

#[test]
fn threads_do_what_they_do_in_node() {
    let all = include_str!("workers_cases.txt").replace("\r\n", "\n");
    let mut failed = String::new();
    for case in all.split("### ").skip(1) {
        let (name, rest) = case.split_once('\n').unwrap();
        let (code, expected) = rest.split_once("---\n").unwrap();
        let (found, _) = run(&[], code);
        if found != expected {
            writeln!(failed, "{name}\nexpected:\n{expected}found:\n{found}").unwrap();
        }
    }
    assert!(failed.is_empty(), "{failed}");
}

#[test]
fn a_worker_that_needs_too_much_memory_ends_alone() {
    check(
        "(async () => {
           await run('const all = []; for (;;) all.push(new Array(1000).fill(1.5))', { resourceLimits: { maxOldGenerationSizeMb: 30 } }).ended;
           await run('tell(new Array(1000).fill(1).length)', { resourceLimits: { maxOldGenerationSizeMb: 1 } }).ended;
           await run('tell(1)').ended;
         })();",
        "online\nerror [\n  'Error',\n  'Error',\n  'ERR_WORKER_OUT_OF_MEMORY',\n  \
         'Worker terminated due to reaching memory limit: JS heap out of memory',\n  'code'\n]\nexit 1\n\
         online\nmessage [ 1000 ]\nexit 0\n\
         online\nmessage [ 1 ]\nexit 0\n",
    );
}

/// Nobody takes them: they count for who sends, up to its bound.
#[test]
fn messages_without_end_reach_the_bound_of_memory() {
    // As long as this one looks at nothing.
    let busy = if cfg!(debug_assertions) { 6000 } else { 1500 };
    let post = "for (;;) parentPort.postMessage(new Uint8Array(1 << 20))";
    let print = "for (;;) process.stdout.write('x'.repeat(1 << 20))";
    for (code, ends) in [(post, "ERR_WORKER_OUT_OF_MEMORY"), (print, "exit 1")] {
        let code = format!(
            "const worker = new Worker({:?}, {{ eval: true, stdout: true, resourceLimits: {{ maxOldGenerationSizeMb: 12 }} }});
             worker.on('error', (error) => console.log(error.code)).on('exit', (code) => console.log('exit', code));
             const until = Date.now() + {busy}; while (Date.now() < until);
             console.log(process.memoryUsage().rss < 400 * 2 ** 20);",
            format!("const {{ parentPort }} = require('worker_threads'); {code}")
        );
        let (found, _) = run(&[], &code);
        assert!(found.contains("true\n") && found.contains(ends), "{found}");
    }
}

/// What a script waits for without going on. The program must not hang, whether it asks for the
/// end of the thread or ends itself.
#[cfg(unix)]
const WAITS: [(&str, &str); 6] = [
    (
        "readSync",
        "const fs = require('fs'), pipe = require('os').tmpdir() + '/bmux-js-pipe-' + process.pid; require('child_process').execFileSync('mkfifo', [pipe]); const fd = fs.openSync(pipe, 'r+'); fs.unlinkSync(pipe); fs.readSync(fd, Buffer.alloc(1))",
    ),
    (
        "spawnSync",
        "require('child_process').spawnSync('sleep', ['30'])",
    ),
    ("execSync", "require('child_process').execSync('sleep 30')"),
    (
        "pbkdf2Sync",
        "require('crypto').pbkdf2Sync('a', 'b', 1e9, 64, 'sha512')",
    ),
    (
        "gzipSync",
        "for (;;) require('zlib').gzipSync(Buffer.alloc(1 << 26), { level: 9 })",
    ),
    (
        "later",
        "require('crypto').pbkdf2('a', 'b', 1e9, 64, 'sha512', () => {})",
    ),
];

#[cfg(unix)]
#[test]
fn a_thread_that_waits_is_ended() {
    for (name, code) in WAITS {
        let start = format!("const w = run({:?});", format!("{code}; tell('after')"));
        let stop = "w.on('online', () => setTimeout(async () => { console.log(await w.terminate()); }, 100));";
        let began = Instant::now();
        let (found, _) = run(&[], &format!("{start}{stop}"));
        let took = began.elapsed();
        let found = found.replace("message [ 'after' ]\n", "");
        assert_eq!(found, "online\nexit 1\n1\n", "{name}");
        assert!(took < Duration::from_secs(15), "{name}: {took:?}");

        let began = Instant::now();
        let exit = "w.on('online', () => setTimeout(() => process.exit(3), 100));";
        let (_, code) = run(&[], &format!("{start}{exit}"));
        let took = began.elapsed();
        assert_eq!(code, Some(3), "{name}");
        assert!(took < Duration::from_secs(15), "{name}: {took:?}");
    }
}

/// The system does not give this one back: opening a pipe that nobody opens to write.
#[cfg(unix)]
#[test]
fn a_thread_that_cannot_be_ended_holds_nobody_up() {
    let code =
        "const fs = require('fs'), pipe = require('os').tmpdir() + '/bmux-js-stuck-' + process.pid;
         require('child_process').execFileSync('mkfifo', [pipe]);
         const worker = run(`const fs = require('fs'); tell('opens'); fs.openSync('${pipe}')`);
         // It sleeps once it is in there. (Elsewhere than on Linux, that is only likely.)
         const sleeps = () => process.platform !== 'linux' || fs.readdirSync('/proc/self/task').some((id) => /^\\d+ .bmux-js-worker. S/.test(fs.readFileSync(`/proc/self/task/${id}/stat`, 'utf8')));
         worker.on('message', function stop() {
           setTimeout(() => {
             if (!sleeps()) return stop();
             worker.terminate().then(() => console.log('never'));
             setTimeout(() => { console.log('goes on'); fs.unlinkSync(pipe); process.exit(4); }, 100);
           }, 300);
         });";
    let began = Instant::now();
    assert_eq!(
        run(&[], code),
        (
            "online\nmessage [ 'opens' ]\ngoes on\n".to_string(),
            Some(4)
        )
    );
    assert!(began.elapsed() < Duration::from_secs(15));
}

/// Everything goes with a thread: memory, address space, files, sockets, timers and programs.
#[cfg(target_os = "linux")]
#[test]
fn threads_leave_nothing_behind() {
    let kinds = [
        "setInterval(() => {}, 1000); const fs = require('fs'); fs.openSync('/dev/null'); fs.createReadStream('/dev/null'); require('net').createServer().listen(0, '127.0.0.1', () => tell('up'))",
        "globalThis.big = require('buffer').Buffer.alloc(4 << 20, 1); fetch; new BroadcastChannel('a'); throw new Error('x')",
        "require('zlib').gzipSync('a'); process.exit(4)",
        "tell('up'); for (;;);",
    ];
    // One takes long in a build for tests.
    let (first, count) = if cfg!(debug_assertions) {
        (12, 40)
    } else {
        (40, 200)
    };
    let code = format!(
        "const kinds = {kinds:?}, fs = require('fs');
         const now = () => {{
           const status = fs.readFileSync('/proc/self/status', 'utf8');
           const of = (name) => +new RegExp(name + ':\\\\s+(\\\\d+)').exec(status)[1];
           return {{ rss: of('VmRSS'), size: of('VmSize'), threads: of('Threads'), files: fs.readdirSync('/proc/self/fd').length }};
         }};
         const one = (code) => new Promise((resolve) => {{
           const worker = new Worker('const {{ parentPort }} = require(\"worker_threads\"), tell = (m) => parentPort.postMessage(m);' + code, {{ eval: true }});
           worker.on('error', () => {{}}).on('message', () => worker.terminate()).on('exit', resolve);
         }});
         (async () => {{
           for (let i = 0; i < {first}; i++) await one(kinds[i % kinds.length]);
           // The system may count a thread for a moment after it told its end.
           const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
           await pause(500);
           const before = now();
           for (let i = 0; i < {count}; i++) await one(kinds[i % kinds.length]);
           let after = now();
           for (let i = 0; i < 100 && (after.threads > before.threads || after.files > before.files); i++) {{
             await pause(100);
             after = now();
           }}
           console.log(after.files - before.files, after.threads - before.threads, after.rss - before.rss < 30000 || [before, after], after.size - before.size < 200000 || [before, after]);
         }})();"
    );
    check(&code, "0 0 true true\n");
}

#[test]
fn a_restricted_run_starts_none_unless_it_may() {
    let directory = Directory::new("workers-access");
    let secret = directory.file("secret.txt", "secret");
    let own = directory.file("own.js", "console.log('runs');");
    let path = |path: &PathBuf| path.to_str().unwrap().replace('\\', "/");
    let (secret, own) = (path(&secret), path(&own));
    let code = "try { new Worker('1', { eval: true }) } catch (error) { console.log(error.code, error.permission); }\nconsole.log(process.permission.has('worker'));";
    let (found, _) = run(&["--permission"], code);
    assert_eq!(found, "ERR_ACCESS_DENIED WorkerThreads\nfalse\n");

    // It may no more than who started it, whatever it says.
    let code = format!(
        "(async () => {{
           await run(\"try {{ require('fs').readFileSync('{secret}'); }} catch (error) {{ tell(error.code, process.permission.has('worker'), process.permission.has('fs.read')); }}\", {{ execArgv: ['--allow-fs-read=*'], env: {{ NODE_OPTIONS: '--allow-fs-read=*' }} }}).ended;
           const worker = new Worker('{own}');
           worker.on('error', (error) => console.log(error.code)).on('exit', (code) => console.log(code));
         }})();"
    );
    let (found, _) = run(&["--permission", "--allow-worker"], &code);
    assert_eq!(
        found,
        "online\nmessage [ 'ERR_ACCESS_DENIED', true, false ]\nexit 0\nERR_ACCESS_DENIED\n1\n"
    );
    let open = format!("--allow-fs-read={own}");
    let code = format!("new Worker('{own}')");
    let (found, _) = run(&["--permission", "--allow-worker", &open], &code);
    assert_eq!(found, "runs\n");
}

/// A link that the script may change opens nothing for its threads.
#[cfg(unix)]
#[test]
fn threads_do_not_look_links_up_again() {
    let directory = Directory::new("workers-links");
    let root = directory.0.path().to_path_buf();
    for name in ["open", "closed", "links"] {
        std::fs::create_dir(root.join(name)).unwrap();
        std::fs::write(root.join(name).join("file"), name).unwrap();
    }
    std::os::unix::fs::symlink(root.join("open"), root.join("links/to")).unwrap();
    let links = root.join("links");
    let links = links.to_str().unwrap();
    let code = format!(
        "const fs = require('fs'), read = \"tell(String(require('fs').readFileSync('{links}/to/file')))\";
         (async () => {{
           await run(read).ended;
           try {{ fs.unlinkSync('{links}/to'); fs.symlinkSync('../closed', '{links}/to'); }} catch (error) {{ console.log(error.code); }}
           await run(\"try {{ \" + read + \" }} catch (error) {{ tell(error.code); }}\").ended;
         }})();"
    );
    let read = format!("--allow-fs-read={links}/to");
    let write = format!("--allow-fs-write={links}");
    let (found, _) = run(&["--permission", "--allow-worker", &read, &write], &code);
    assert!(
        !found.contains("closed") && found.contains("message [ 'open' ]"),
        "{found}"
    );
}

#[test]
fn modules_run_before_the_script_of_a_thread() {
    let directory = Directory::new("workers-preload");
    let first = directory.file(
        "first.js",
        "globalThis.first = (globalThis.first ?? 0) + 1;",
    );
    // As people write it: in an address, the path of `//?/C:` would end at the question mark.
    let shown = |path: &PathBuf| {
        let path = path.to_str().unwrap().replace('\\', "/");
        path.strip_prefix("//?/").unwrap_or(&path).to_string()
    };
    let first = shown(&first);
    let module = directory.file(
        "script.mjs",
        "import { workerData } from 'node:worker_threads'; console.log(first, workerData, process.argv.length, await 5);",
    );
    let module = shown(&module);
    check(
        &format!(
            "new Worker('{module}', {{ workerData: 1, argv: ['a'], execArgv: ['--require', '{first}', '--import=file://{}{first}'] }})",
            if first.starts_with('/') { "" } else { "/" }
        ),
        "1 1 3 5\n",
    );
}

#[test]
fn a_hundred_threads_at_once() {
    check(
        "(async () => {
           const all = Array.from({ length: 100 }, (_, i) => new Worker('const { parentPort, workerData } = require(\"worker_threads\"); parentPort.once(\"message\", (m) => parentPort.postMessage(m + workerData));', { eval: true, workerData: i }));
           for (const worker of all) worker.postMessage(1);
           const answers = await Promise.all(all.map((worker) => heard(worker, 'message')));
           console.log(answers.reduce((a, b) => a + b));
         })();",
        "5050\n",
    );
}

/// Sockets with a path are closed to threads as to who started them.
#[cfg(unix)]
#[test]
fn threads_reach_no_more_sockets() {
    let directory = Directory::new("workers-sockets");
    let root = std::fs::canonicalize(directory.0.path()).unwrap();
    for name in ["open", "closed"] {
        std::fs::create_dir(root.join(name)).unwrap();
    }
    let _server = std::os::unix::net::UnixListener::bind(root.join("closed/s")).unwrap();
    std::os::unix::fs::symlink(root.join("closed/s"), root.join("open/link")).unwrap();
    let open = root.join("open");
    let code = format!(
        "(async () => {{
           const code = `const net = require('net'), root = '{}/';
             const show = (what, thing, good) => thing.on('error', (error) => tell(what, error.code, error.permission)).on(good, () => {{ tell(what); thing.close(); }});
             show('open', net.createServer().listen(root + 'open/s').once('listening', () => {{
               show('link', net.connect(root + 'open/link')).on('close', () => show('closed', require('http').get({{ socketPath: root + 'closed/s' }}))
                 .on('close', () => show('listen', net.createServer().listen(root + 'closed/new'))));
             }}), 'listening');`;
           await run(code, {{ execArgv: ['--allow-fs-read=*', '--allow-fs-write=*'] }}).ended;
         }})();",
        root.display()
    );
    let read = format!("--allow-fs-read={}", open.display());
    let write = format!("--allow-fs-write={}", open.display());
    let options = [
        "--permission",
        "--allow-worker",
        "--allow-net",
        "--allow-listen",
        &read,
        &write,
    ];
    let (found, _) = run(&options, &code);
    assert_eq!(
        found,
        "online\nmessage [ 'open' ]\nmessage [ 'link', 'ERR_ACCESS_DENIED', 'FileSystemRead' ]\n\
         message [ 'closed', 'ERR_ACCESS_DENIED', 'FileSystemRead' ]\n\
         message [ 'listen', 'ERR_ACCESS_DENIED', 'FileSystemWrite' ]\nexit 0\n"
    );
    assert!(!root.join("closed/new").exists());
}
