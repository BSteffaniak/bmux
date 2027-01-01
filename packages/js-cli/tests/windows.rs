//! What only Windows has: names of variables without a case, and programs that end without signals.
#![cfg(windows)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The programs of tests.

use std::process::{Command, Stdio};

fn run(code: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .args(["-e", code])
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    [&output.stdout, &output.stderr]
        .map(|text| String::from_utf8_lossy(text))
        .concat()
}

/// `variables.txt` holds a script and what Node 22 prints for it where the system says `Path`.
#[test]
fn variables_have_names_of_any_case() {
    let all = include_str!("variables.txt").replace("\r\n", "\n");
    let (code, expected) = all.split_once("---\n").unwrap();
    // (Started from some shells, it is `PATH`.)
    let path = std::env::vars().find(|(name, _)| name.eq_ignore_ascii_case("path"));
    let path = format!("\"{}\"", path.unwrap().0);
    assert_eq!(run(code), expected.replace("\"Path\"", &path));
}

#[test]
fn threads_that_share_variables_find_them_too() {
    let code = "const { Worker, SHARE_ENV } = require('worker_threads');
        process.env.Zz_One = 1;
        new Worker('console.log(process.env.ZZ_ONE); process.env.zz_one = 2; delete process.env.SHARED_never', { eval: true, env: SHARE_ENV })
          .on('exit', () => console.log(Object.keys(process.env).filter((name) => /^zz/i.test(name)), process.env.zZ_oNE, typeof process.env.PATH));";
    assert_eq!(run(code), "1\n[ 'Zz_One' ] 2 string\n");
}

/// (Node 22 prints the same.)
#[test]
fn programs_are_ended_by_their_number() {
    let code = "const { spawn } = require('child_process'), attempt = (...a) => { try { return process.kill(...a); } catch (e) { return e.code; } };
        const child = spawn(process.execPath, ['-e', 'console.log(1); setInterval(() => {}, 1000)'], { stdio: ['ignore', 'pipe', 'inherit'] });
        child.stdout.once('data', () => {
          console.log(attempt(process.pid, 0), attempt(child.pid, 0), attempt(child.pid, 'SIGHUP'), attempt(-5, 0), attempt(child.pid));
          child.on('exit', (...a) => console.log(...a));
        });";
    assert_eq!(run(code), "true true ENOSYS ESRCH true\n1 null\n");
}

/// (Node 22 prints the same.)
#[test]
fn programs_end_with_the_names_of_signals() {
    let code = "const cp = require('child_process');
        const one = (signal) => new Promise((resolve) => {
          const child = cp.spawn(process.execPath, ['-e', 'console.log(1); setInterval(() => {}, 1000)'], { stdio: ['ignore', 'pipe', 'inherit'] });
          child.stdout.once('data', () => { console.log(child.kill(signal), child.killed); });
          child.on('exit', (...a) => { console.log(signal, ...a); resolve(); });
        });
        (async () => {
          for (const signal of ['SIGTERM', 'SIGKILL', 'SIGHUP', 'SIGBREAK']) await one(signal);
          for (const code of ['process.abort()', 'process.kill(process.pid, \"SIGKILL\")']) {
            const { status, signal, stdout } = cp.spawnSync(process.execPath, ['-e', 'process.on(\"exit\", () => console.log(1)); ' + code], { encoding: 'utf8' });
            console.log(status, signal, stdout === '');
          }
          console.log(Object.entries(require('os').constants.signals).join(' '));
        })();";
    assert_eq!(
        run(code),
        "true true\nSIGTERM null SIGTERM\ntrue true\nSIGKILL null SIGKILL\n\
         true true\nSIGHUP null SIGKILL\ntrue true\nSIGBREAK null SIGKILL\n\
         134 null true\n1 null true\n\
         SIGHUP,1 SIGINT,2 SIGQUIT,3 SIGILL,4 SIGABRT,22 SIGFPE,8 SIGKILL,9 SIGSEGV,11 \
         SIGTERM,15 SIGBREAK,21 SIGWINCH,28\n"
    );
}
