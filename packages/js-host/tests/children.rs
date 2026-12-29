//! Programs that scripts start with `child_process`.
//!
//! `children_cases.txt` holds scripts and what Node 24 prints for them.
#![cfg(unix)] // They start programs of Unix.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

mod support;

use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use bmux_js_host::{Access, Limits, Permissions};
use rustix::io::Errno;
use support::{ROOT, Run, check, run_by, run_in, run_with};

fn limits(time: Duration) -> Limits {
    Limits {
        run_time: Some(time),
        ..Limits::default()
    }
}

const LONG: Duration = Duration::from_secs(60);

fn argv() -> Vec<String> {
    vec!["bmux".to_string()]
}

/// `text` as a string of a script.
fn quoted(text: &str) -> String {
    format!("{text:?}")
}

/// What scripts begin with, which gives them the programs of this machine and a directory.
fn tools(directory: &Path) -> String {
    let path = std::env::var("PATH").unwrap();
    format!(
        "const cp = require('child_process'), log = console.log;
         process.env.PATH = {};
         process.env.BMUX_TEST_DIRECTORY = {};
         process.env.NODE_NO_WARNINGS = '1';\n",
        quoted(&path),
        quoted(&directory.to_string_lossy())
    )
}

/// Who counts what is left in this process has it alone.
static PROCESS: RwLock<()> = RwLock::new(());

/// A directory that is gone after the test.
struct Directory(
    PathBuf,
    #[allow(dead_code)] Option<RwLockReadGuard<'static, ()>>,
);

impl Directory {
    fn new(name: &str) -> Self {
        let shared = PROCESS.read().unwrap_or_else(PoisonError::into_inner);
        Self::alone(name, Some(shared))
    }

    fn alone(name: &str, shared: Option<RwLockReadGuard<'static, ()>>) -> Self {
        let name = format!("bmux-js-{name}-{}", std::process::id());
        let path = bmux_test_tmp::root().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Self(path, shared)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(time: Duration, directory: &Path, program: &str) -> Run {
    let program = tools(directory) + program;
    run_with(limits(time), argv(), |host| host.run_code(&program))
}

/// Whether the process with the number in `file` is over.
fn is_over(file: &Path) -> bool {
    let id = std::fs::read_to_string(file).unwrap();
    let id = rustix::process::Pid::from_raw(id.trim().parse().unwrap()).unwrap();
    // It has a moment for that.
    for _ in 0..200 {
        if rustix::process::test_kill_process(id).is_err() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn programs_print_what_node_prints() {
    let directory = Directory::new("children");
    // The recording has the numbers of Linux.
    let mut cases = include_str!("children_cases.txt").to_string();
    for (number, error) in [(105, Errno::NOBUFS), (110, Errno::TIMEDOUT)] {
        let recorded = format!("errno: -{number},");
        assert!(cases.contains(&recorded), "{recorded}");
        cases = cases.replace(&recorded, &format!("errno: -{},", error.raw_os_error()));
    }
    check(&cases, |program| run(LONG, &directory.0, program));
}

/// A program that the script waits for ends with it.
#[test]
fn a_time_limit_ends_what_the_script_waits_for() {
    let directory = Directory::new("children-limit");
    let start = Instant::now();
    let program = "cp.execSync('echo $$ > $BMUX_TEST_DIRECTORY/pid; exec sleep 30'); log('never');";
    let run = run(Duration::from_secs(3), &directory.0, program);
    assert_eq!((run.out.as_str(), run.code), ("", 124), "{}", run.err);
    assert!(start.elapsed() < Duration::from_secs(20));
    assert!(is_over(&directory.0.join("pid")));
}

/// One that writes without end waits for the script, and one that never reads does not hold it up.
#[test]
fn nothing_grows_and_nothing_hangs() {
    let directory = Directory::new("children-bounds");
    let run = run(
        LONG,
        &directory.0,
        "(async () => {
            const endless = cp.spawn('yes');
            await new Promise((done) => setTimeout(done, 100));
            log(endless.stdout.readableLength <= 2 * endless.stdout.readableHighWaterMark);
            const ended = (child) => new Promise((done) => child.on('close', (...all) => done(all)));
            setTimeout(() => endless.stdout.destroy(), 10);
            log(await ended(endless));

            const deaf = cp.spawn('sleep', ['30']);
            log(deaf.stdin.write(Buffer.alloc(1_000_000)));
            const closes = new Promise((done) => deaf.stdin.on('close', done).on('error', () => {}));
            setTimeout(() => deaf.kill(), 20);
            log(await ended(deaf));
            await closes;

            // A pipe is closed, whatever still waits in it.
            const slow = cp.spawn('sh', ['-c', 'sleep 2; wc -c']);
            slow.stdin.on('error', () => {}).write(Buffer.alloc(1_000_000));
            setTimeout(() => slow.stdin.destroy(), 20);
            let count = '';
            slow.stdout.on('data', (text) => { count += text; });
            await ended(slow);
            log(Number(count) > 0, Number(count) < 1_000_000);

            // What it started keeps the pipe.
            const parent = cp.spawn('sh', ['-c', 'sleep 30 & echo $!']);
            let id = '';
            parent.stdout.on('data', (text) => { id += text; });
            let isClosed = false;
            const closed = ended(parent).then(() => { isClosed = true; });
            await new Promise((done) => parent.on('exit', done));
            await new Promise((done) => setTimeout(done, 50));
            log(isClosed);
            process.kill(Number(id));
            await closed;
            log(isClosed);

            // Both pipes are full in turn.
            const both = 'i=0; while [ $i -lt 200 ]; do head -c 1000 /dev/zero; head -c 1000 /dev/zero >&2; i=$((i+1)); done; cat';
            const { stdout, stderr } = cp.spawnSync('sh', ['-c', both], { input: Buffer.alloc(300_000) });
            log(stdout.length, stderr.length);
        })();",
    );
    let expected = "true\n[ null, 'SIGPIPE' ]\nfalse\n[ null, 'SIGTERM' ]\ntrue true\nfalse\ntrue\n500000 200000\n";
    assert_eq!((run.out.as_str(), run.err.as_str()), (expected, ""));
}

/// What it says to the user is not lost, unless the script says where it goes.
#[test]
fn errors_of_a_program_go_on() {
    let directory = Directory::new("children-errors");
    let run = run(
        LONG,
        &directory.0,
        "cp.execSync('echo one >&2');
        cp.execSync('echo two >&2', { stdio: 'pipe' });
        cp.execFileSync('sh', ['-c', 'echo three >&2']);",
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("", "one\nthree\n"));
}

/// What a program writes that the script waits for counts as its memory.
#[test]
fn output_does_not_fill_the_memory() {
    let directory = Directory::new("children-memory");
    let limits = Limits {
        heap_bytes: Some(32 << 20),
        ..limits(LONG)
    };
    let program = tools(&directory.0)
        + "cp.spawnSync('sh', ['-c', 'cd $BMUX_TEST_DIRECTORY; echo $$ > pid; head -c 100000000 /dev/zero; echo > whole'], { maxBuffer: Infinity });
           log('never');";
    let run = run_with(limits, argv(), |host| host.run_code(&program));
    assert_eq!(run.out, "");
    assert!(run.err.contains("memory"), "{}", run.err);
    assert!(is_over(&directory.0.join("pid")));
    // It did not get to write all of it.
    assert!(!directory.0.join("whole").exists());
}

/// Neither threads nor programs that the system still knows.
#[cfg(target_os = "linux")]
#[test]
fn nothing_is_left_of_many_programs() {
    let _alone = PROCESS.write().unwrap_or_else(PoisonError::into_inner);
    let directory = Directory::alone("children-many", None);
    let run = run(
        LONG,
        &directory.0,
        "const fs = require('fs');
        // Any thread can end meanwhile.
         const nameOf = (id) => { try { return fs.readFileSync(`/proc/self/task/${id}/comm`, 'utf8'); } catch { return ''; } };
         const threads = () => fs.readdirSync('/proc/self/task').filter((id) => /^bmux-js-(child|pipe)/.test(nameOf(id))).length;
        const ids = [];
        (async () => {
            for (let i = 0; i < 200; i++) {
                const child = cp.spawn('sh', ['-c', 'cat; exit 7']);
                ids.push(child.pid);
                child.stdin.end('x');
                await new Promise((done) => child.on('close', done));
            }
            await Promise.all(Array.from({ length: 50 }, () => new Promise((done) => cp.exec('echo x', (error, text) => { if (text === 'x\\n') done(); }))));
            const left = ids.filter((id) => { try { process.kill(id, 0); return true; } catch { return false; } });
            for (let i = 0; i < 100 && threads() > 0; i++) await new Promise((done) => setTimeout(done, 10));
            log(left.length, threads());
        })();",
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("0 0\n", ""));
}

#[test]
fn programs_need_permission() {
    let directory = Directory::new("children-access");
    let run = |child_process: bool| {
        let access = Access::Restricted(Permissions {
            child_process,
            ..Permissions::default()
        });
        let program = tools(&directory.0)
            + "for (const name of ['spawn', 'spawnSync', 'exec', 'execSync', 'execFile', 'execFileSync']) {
                try { cp[name]('true'); log(name); } catch (error) { log(name, error.code, error.permission, error.resource); }
            }
            const child = new cp.ChildProcess();
            try { child.spawn({ file: 'true', args: ['true'] }); log('ChildProcess'); } catch (error) { log(error.code); }";
        run_in(Path::new(ROOT), limits(LONG), access, argv(), |host| {
            host.run_code(&program)
        })
    };
    let refused = run(false);
    let expected = "spawn ERR_ACCESS_DENIED ChildProcess true
spawnSync ERR_ACCESS_DENIED ChildProcess true
exec ERR_ACCESS_DENIED ChildProcess /bin/sh
execSync ERR_ACCESS_DENIED ChildProcess /bin/sh
execFile ERR_ACCESS_DENIED ChildProcess true
execFileSync ERR_ACCESS_DENIED ChildProcess true
ERR_ACCESS_DENIED
";
    assert_eq!((refused.out.as_str(), refused.err.as_str()), (expected, ""));
    let allowed = run(true);
    let expected = "spawn\nspawnSync\nexec\nexecSync\nexecFile\nexecFileSync\nChildProcess\n";
    assert_eq!(allowed.out, expected);
    let warning = "SecurityWarning: Programs that a restricted run may start";
    assert_eq!(allowed.err.matches(warning).count(), 1, "{}", allowed.err);
}

/// A program that runs scripts by another name than its own, or as a command.
#[test]
fn scripts_start_the_program_again() {
    let run = |find: fn() -> Option<String>, program: &str| {
        let argv = vec!["/bin/sh".to_string(), "a.js".to_string()];
        let by = Some(("-c", find));
        let program = format!("const log = console.log;{program}");
        let run = run_by(
            Path::new(ROOT),
            limits(LONG),
            Access::Open,
            argv,
            by,
            |host| host.run_code(&program),
        );
        assert_eq!(run.err, "");
        run.out
    };
    let names = "log(process.argv, process.execPath, process.argv0, Object.keys(process)[0]);
        process.argv.push(1);
        log(process.argv.length);
        process.argv = [2];
        process.execPath += 3;
        log(process.argv, process.execPath);";
    assert_eq!(
        run(|| Some("/data/again".to_string()), names),
        "[ '/data/again', 'a.js' ] /data/again /data/again argv\n3\n[ 2 ] /data/again3\n"
    );
    assert_eq!(
        run(|| None, names),
        "[ '/bin/sh', 'a.js' ] /bin/sh /bin/sh argv\n3\n[ 2 ] /bin/sh3\n"
    );
    // Put in place before it was read.
    assert_eq!(
        run(|| unreachable!(), "process.argv = 1; log(process.argv);"),
        "1\n"
    );
    let start = "log(require('child_process').execFileSync('/bin/sh', ['echo $0; exit 0', 'x'], { encoding: 'utf8' }));";
    assert_eq!(run(|| None, start), "x\n\n");
}

#[test]
fn what_is_missing_says_so() {
    let directory = Directory::new("children-missing");
    let run = run(
        LONG,
        &directory.0,
        "const say = (act) => { try { act(); log('taken'); } catch (error) { log(error.code, error.message); } };
        say(() => cp.spawn('true', { stdio: ['pipe', 'pipe', 'pipe', 'pipe'] }));
        process.env.PATH = '/there/is/no/such';
        log(cp.spawnSync('node').error.message);
        cp.exec('node', (error) => log(error.code));",
    );
    let expected = "ERR_METHOD_NOT_IMPLEMENTED Node's child_process.spawn() with more than three streams is not available in bmux js
spawnSync node ENOENT: Node is not in PATH, and bmux js does not stand in for it
127
";
    assert_eq!((run.out.as_str(), run.err.as_str()), (expected, ""));
}

/// Programs that projects run first.
#[test]
fn git_tells_its_version() {
    let directory = Directory::new("children-git");
    let run = run(
        LONG,
        &directory.0,
        "cp.exec('git --version', (error, text) => log(error?.code ?? /^git version \\d+\\./.test(text)));",
    );
    // There may be none: 127 of the shell.
    assert!(["true\n", "127\n"].contains(&run.out.as_str()), "{run:?}");
}
