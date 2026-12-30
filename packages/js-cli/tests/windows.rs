//! What only Windows has: names of variables without a case.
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

/// `variables.txt` holds a script and what Node 22 prints for it.
#[test]
fn variables_have_names_of_any_case() {
    let all = include_str!("variables.txt").replace("\r\n", "\n");
    let (code, expected) = all.split_once("---\n").unwrap();
    assert_eq!(run(code), expected);
}

#[test]
fn threads_that_share_variables_find_them_too() {
    let code = "const { Worker, SHARE_ENV } = require('worker_threads');
        process.env.Zz_One = 1;
        new Worker('console.log(process.env.ZZ_ONE); process.env.zz_one = 2; delete process.env.SHARED_never', { eval: true, env: SHARE_ENV })
          .on('exit', () => console.log(Object.keys(process.env).filter((name) => /^zz/i.test(name)), process.env.zZ_oNE, typeof process.env.PATH));";
    assert_eq!(run(code), "1\n[ 'Zz_One' ] 2 string\n");
}
