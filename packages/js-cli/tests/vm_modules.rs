//! `vm.SourceTextModule` and `vm.SyntheticModule`, which are there with
//! `--experimental-vm-modules`. The programs are in `vm_modules`, with what Node 24 prints for them.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The processes of tests.

use std::path::Path;
use std::process::{Command, Stdio};

const OPTION: &str = "--experimental-vm-modules";

fn run(args: &[&str], node_options: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .arg("--as-node")
        .args(args)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vm_modules"))
        .stdin(Stdio::null())
        .env("NODE_OPTIONS", node_options)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    [output.stdout, output.stderr]
        .map(|text| String::from_utf8(text).unwrap())
        .concat()
}

#[track_caller]
fn check(file: &str, expected: &str) {
    let (output, expected) = (run(&[OPTION, file], ""), expected.replace("\r\n", "\n"));
    for (at, (line, expected)) in output.lines().zip(expected.lines()).enumerate() {
        assert_eq!(line, expected, "line {}", at + 1);
    }
    assert_eq!(output.lines().count(), expected.lines().count(), "{output}");
}

#[test]
fn the_classes_are_as_in_node() {
    check("classes.mjs", include_str!("vm_modules/classes.out"));
}

#[test]
fn modules_are_connected_as_in_node() {
    check("linking.mjs", include_str!("vm_modules/linking.out"));
}

#[test]
fn imports_are_answered_as_in_node() {
    check("imports.mjs", include_str!("vm_modules/imports.out"));
}

/// `import()` in what `eval` and `Function` make is one of the file that calls them.
#[test]
fn made_code_imports_as_its_maker() {
    for file in ["derived.mjs", "derived.cjs"] {
        assert_eq!(
            run(&[file], ""),
            "function function function function function function\n"
        );
    }
}

/// Also for threads and for programs that this one starts.
#[test]
fn only_the_option_makes_them_there() {
    let code = "const { SourceTextModule } = require('vm');
        const { fork } = require('child_process'), { Worker } = require('worker_threads');
        console.log(typeof SourceTextModule);
        const code = \"console.log('thread', typeof require('vm').SyntheticModule)\";
        new Worker(code, { eval: true }).on('exit', () => {
            require('child_process').spawnSync(process.execPath, [...process.execArgv.filter((one) => one.startsWith('--')), '-p', 'typeof require(\"vm\").Module'], { stdio: 'inherit' });
        });";
    let without = "undefined\nthread undefined\nundefined\n";
    let with = "function\nthread function\nfunction\n";
    assert_eq!(run(&["-e", code], ""), without);
    assert_eq!(run(&[OPTION, "-e", code], ""), with);
    assert_eq!(run(&["-e", code], OPTION), with);
    let named = "import { SourceTextModule } from 'vm'; console.log(typeof SourceTextModule)";
    let args = ["--input-type=module", "-e", named];
    assert!(run(&args, "").contains("SyntaxError"));
    assert_eq!(run(&args, OPTION), "function\n");
}

/// A test runner has a context for each file, whose modules import by a function that knows the
/// context.
#[test]
fn modules_go_with_their_context() {
    let code = "
        const vm = require('vm');
        async function one() {
            const context = vm.createContext({ data: Array.from({ length: 2000 }, (_, i) => ({ i })) });
            const options = {
                context, identifier: 'one', filename: 'one', initializeImportMeta(meta) { meta.context = context; },
                importModuleDynamically: async () => { const { SyntheticModule } = vm; const made = new SyntheticModule(['x'], () => context.data, { context }); await made.evaluate(); return made; },
            };
            const module = new vm.SourceTextModule('export const own = [data, import.meta, await import(1)]', options);
            await module.link(() => {});
            await module.evaluate();
            await vm.runInContext('import(2)', context, options);
        }
        (async () => {
            const sizes = [];
            for (let round = 0; round < 6; round++) {
                for (let i = 0; i < 8; i++) await one();
                await new Promise((done) => { setTimeout(done, 1); });
                sizes.push(process.memoryUsage().heapUsed);
            }
            // 2.7 MB, and 10.9 if the contexts stay.
            console.log(sizes.at(-1) < 5e6 ? 'ok' : sizes);
        })();";
    assert_eq!(run(&[OPTION, "-e", code], ""), "ok\n");
}
