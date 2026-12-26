//! Work on files while a pipe is full.
#![allow(clippy::disallowed_methods)] // The files of tests.
#![cfg(target_os = "linux")]

mod support;

use bmux_js_host::Limits;
use support::run_with;

/// Two writes that wait for who reads the pipe hold back neither that reader nor work on other
/// files, whichever is asked for first.
#[test]
fn a_full_pipe_holds_nothing_else_back() {
    use rustix::fs::{CWD, FileType, Mode, mknodat};
    let directory = bmux_test_tmp::root().join(format!("bmux-js-fs-pipe-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let mode = Mode::RUSR | Mode::WUSR;
    mknodat(CWD, directory.join("pipe"), FileType::Fifo, mode, 0).unwrap();
    let limits = Limits {
        run_time: Some(std::time::Duration::from_secs(60)),
        ..Limits::default()
    };
    let argv = vec!["bmux".to_string(), directory.display().to_string()];
    let run = run_with(limits, argv, |host| {
        host.run_code(
            "const fs = require('fs'); const at = (name) => require('path').join(process.argv[1], name);
             const pipe = fs.openSync(at('pipe'), 'r+'), part = Buffer.alloc(10 << 20, 'a');
             let written = 0, read = 0;
             for (let i = 0; i < 2; i++) fs.write(pipe, part, 0, part.length, null, (error, count) => { written += count; });
             fs.stat(at('pipe'), (error, stats) => {
                 console.log('stat', stats.isFIFO(), written);
                 const file = fs.openSync(at('file'), 'w'), other = Buffer.alloc(12 << 20);
                 fs.write(file, other, 0, other.length, null, (error, count) => {
                     console.log('other', count === other.length, written);
                     const out = fs.createWriteStream(at('copy'));
                     const next = () => fs.read(pipe, Buffer.alloc(1 << 20), 0, 1 << 20, null, (error, count, buffer) => {
                         read += count;
                         const go = () => { if (read < 20 << 20) next(); else out.end(() => console.log(read === written, fs.statSync(at('copy')).size === read)); };
                         if (out.write(buffer.subarray(0, count))) go(); else out.once('drain', go);
                     });
                     next();
                 });
             });",
        )
    });
    std::fs::remove_dir_all(&directory).unwrap();
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("stat true 0\nother true 0\ntrue true\n", "")
    );
}
