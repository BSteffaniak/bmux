//! What unfinished work on files holds outside of the script's memory, and streams of files that
//! are larger than that memory. In a file of its own: it looks at the memory of the process.
#![allow(clippy::disallowed_methods)] // The files of tests.

mod support;

use std::path::PathBuf;

use bmux_js_host::Limits;
use support::run_with;

const MIB: usize = 1 << 20;

/// The most memory this process had so far, where the system tells.
fn peak() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))?;
    let kib: usize = line.trim().strip_suffix(" kB")?.parse().ok()?;
    Some(kib * 1024)
}

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let name = format!("bmux-js-fs-memory-{}", std::process::id());
        let path = bmux_test_tmp::root().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `code` in 24 MB, and checks that it takes not much more outside of them.
#[track_caller]
fn check(directory: &Directory, code: &str, expected: &str) {
    let limits = Limits {
        heap_bytes: Some(24 * MIB),
        ..Limits::default()
    };
    let before = peak();
    let argv = vec!["bmux".to_string(), directory.0.display().to_string()];
    let run = run_with(limits, argv, |host| {
        host.run_code(&format!(
            "const fs = require('fs'); const at = (name) => require('path').join(process.argv[1], name);
             const same = (count, wanted) => {{ if (count !== wanted) throw new Error(count); }};
             {code}"
        ))
    });
    assert_eq!((run.out.as_str(), run.err.as_str()), (expected, ""));
    if let (Some(before), Some(after)) = (before, peak()) {
        // (The system counts roughly, and what was the peak before can be less now.)
        let more = after.saturating_sub(before) / MIB;
        assert!(more < 100, "{more} MB more for {code}");
    }
}

#[test]
fn what_is_unfinished_holds_little_memory() {
    let directory = Directory::new();
    // 1.6 GB, if all were copied when they are asked for.
    check(
        &directory,
        "const buffer = Buffer.alloc(8 << 20, 'a'); let left = 200, closed = false;
         const fd = fs.openSync(at('file'), 'w+');
         for (let i = 0; i < 200; i++) fs.write(fd, buffer, 0, buffer.length, 0, (error, count) => {
             if (error) throw error;
             same(count, buffer.length);
             if (--left === 0) console.log('written', fs.statSync(at('file')).size);
         });
         // Of what was asked for before, everything is still written.
         fs.close(fd, () => { closed = true; });
         process.on('exit', () => console.log('closed', closed));",
        "written 8388608\nclosed true\n",
    );
    check(
        &directory,
        "const buffer = Buffer.alloc(8 << 20); let left = 200;
         const fd = fs.openSync(at('file'));
         for (let i = 0; i < 200; i++) fs.read(fd, buffer, 0, buffer.length, 0, (error, count) => {
             if (error) throw error;
             same(count, buffer.length);
             if (--left === 0) console.log('read', buffer[0] + buffer.at(-1) === 194);
         });
         // Results wait for the script.
         for (let i = 0; i < 1e6; i++);",
        "read true\n",
    );
    // A buffer that is gone before its turn is no error of the host.
    check(
        &directory,
        "const fd = fs.openSync(at('other'), 'w'); const counts = new Set();
         const write = (buffer) => {
             fs.write(fd, buffer, 0, buffer.length, 0, (error, count) => counts.add(error ? error.code : count));
         };
         const buffer = new Uint8Array(3 << 20), gone = new Uint8Array(1 << 20);
         for (let i = 0; i < 6; i++) write(buffer);
         write(gone);
         structuredClone(gone.buffer, { transfer: [gone.buffer] });
         process.on('exit', () => console.log(counts));",
        "Set(2) { 3145728, 0 }\n",
    );
    // 192 MB through 24.
    check(
        &directory,
        "(async () => {
         const { pipeline } = require('stream/promises');
         const part = Buffer.alloc(1 << 20, '0123456789abcdef');
         const out = fs.createWriteStream(at('large'));
         for (let i = 0; i < 192; i++) if (!out.write(part)) await new Promise((go) => out.once('drain', go));
         await new Promise((go) => out.end(go));
         await pipeline(fs.createReadStream(at('large')), fs.createWriteStream(at('copy')));
         let size = 0;
         for await (const chunk of fs.createReadStream(at('copy'))) {
             same(chunk[0], 48);
             size += chunk.length;
         }
         console.log(size >> 20); })();",
        "192\n",
    );
}
