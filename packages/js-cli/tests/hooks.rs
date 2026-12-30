//! `registerHooks` and `register` of Node's `module`. The programs are in `hooks`, with what Node 24 prints for
//! them.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The processes of tests.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn programs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/hooks")
}

fn program(directory: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bmux-js"));
    command
        .args(args)
        .current_dir(directory)
        .stdin(Stdio::null())
        .env("NO_COLOR", "1");
    command
}

/// Standard output and error of a run in `directory`.
fn run(directory: &Path, args: &[&str]) -> (String, String) {
    let output = program(directory, args).output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (text(&output.stdout), text(&output.stderr))
}

/// A checkout on Windows may have other ends of lines.
fn lines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

#[test]
fn hooks_are_as_in_node() {
    let (output, errors) = run(&programs(), &["cases.mjs"]);
    let expected = lines(include_str!("hooks/cases.out"));
    for (at, (line, expected)) in output.lines().zip(expected.lines()).enumerate() {
        assert_eq!(line, expected, "line {}, {errors}", at + 1);
    }
    assert_eq!(output.lines().count(), expected.lines().count(), "{errors}");
}

/// `main.txt` has the arguments of each run.
#[test]
fn the_program_itself_goes_through_hooks() {
    let mut output = String::new();
    for line in lines(include_str!("hooks/main.txt")).lines() {
        let args: Vec<_> = line.split(' ').collect();
        let (printed, errors) = run(&programs(), &[&["--as-node"], &args[..]].concat());
        assert_eq!(errors, "", "{line}");
        output.push_str(&format!("# {line}\n{printed}"));
    }
    assert_eq!(output, lines(include_str!("hooks/main.out")));
}

/// Unlike in Node, where a hook that requires something calls itself for it.
#[test]
fn what_a_hook_loads_goes_past_it() {
    let code = r#"
        const { registerHooks } = require("module");
        const names = [];
        const helping = (letter) => ({
            resolve(name, context, next) {
                names.push(`${letter} ${name}`);
                const helps = require("./helper.cjs").helper;
                return next(name, context);
            },
            load(url, context, next) {
                names.push(`${letter} loads`);
                require("./m.mjs");
                return next(url, context);
            },
        });
        registerHooks(helping("a"));
        registerHooks(helping("b"));
        require("./b.cjs");
        console.log(names.join());
        const circle = registerHooks({
            load(url, context, next) {
                if (url.endsWith("deep.mjs")) require("./circle.mjs");
                return next(url, context);
            },
        });
        import("./circle.mjs").catch((error) => console.log(error.code));
    "#;
    let (output, errors) = run(&programs(), &["--eval", code]);
    assert_eq!(errors, "");
    let expected =
        "b ./b.cjs,a ./helper.cjs,a ./b.cjs,b loads,a ./m.mjs,a loads,a loads,b ./a.cjs,";
    assert!(output.starts_with(expected), "{output}");
    assert!(output.ends_with("\nERR_REQUIRE_CYCLE_MODULE\n"), "{output}");
}

/// A module that is in no file imports others by their whole URLs.
#[test]
fn a_module_of_a_hook_imports_files() {
    let code = r#"
        const { registerHooks } = require("module");
        const file = JSON.stringify(require("url").pathToFileURL("./m.mjs").href);
        registerHooks({
            resolve: (name, context, next) => (name === "our:x" ? { url: name, shortCircuit: true } : next(name, context)),
            load: (url, context, next) => (url === "our:x" ? { format: "module", source: `export { default } from ${file}`, shortCircuit: true } : next(url, context)),
        });
        import("our:x").then((all) => console.log(all.default));
    "#;
    let (output, errors) = run(&programs(), &["--eval", code]);
    assert_eq!((&*output, &*errors), ("module\n", ""));
}

/// The import for which a hook ran a module of its own fails, but that module ran.
#[test]
fn what_a_hook_ran_stays_when_an_import_fails() {
    let code = r#"
        const { registerHooks } = require("module");
        const used = [];
        const use = () => used.push(require("./counted.mjs"));
        registerHooks({
            resolve(name, context, next) {
                if (name === "our:fails") return { url: name, shortCircuit: true };
                if (name === "./m.mjs") {
                    use();
                    return next(require("url").pathToFileURL("./m.mjs").href);
                }
                return next(name, context);
            },
            load(url, context, next) {
                if (url !== "our:fails") return next(url, context);
                const source = "import './m.mjs'; import 'node:nowhere';";
                return { format: "module", source, shortCircuit: true };
            },
        });
        (async () => {
            for (let i = 0; i < 2; i++) await import("our:fails").catch((error) => console.log(error.code));
            use();
            used.push(await import("./counted.mjs"));
            console.log(used.length, runs, used.every((one) => one === used[0]));
        })();
    "#;
    let (output, errors) = run(&programs(), &["--eval", code]);
    let expected = "ERR_UNKNOWN_BUILTIN_MODULE\nERR_UNKNOWN_BUILTIN_MODULE\n4 1 true\n";
    assert_eq!((&*output, &*errors), (expected, ""));
}

/// Node 24 ignores them for `import`, but not for `require`.
#[test]
fn hooks_change_the_conditions_of_imports() {
    let code = r#"
        import { registerHooks } from "module";
        registerHooks({ resolve: (name, context, next) => next(name, { ...context, conditions: ["mine"] }) });
        console.log((await import("pkg")).default, import.meta.resolve("pkg").endsWith("/mine.cjs"));
    "#;
    let args = ["--as-node", "--input-type=module", "--eval", code];
    let (output, errors) = run(&programs(), &args);
    assert_eq!((&*output, &*errors), ("mine true\n", ""));
}

/// What hooks name is read with the permissions of the script.
#[test]
fn hooks_open_nothing() {
    let code = r#"
        const { registerHooks } = require("module");
        const { pathToFileURL } = require("url");
        const closed = pathToFileURL(process.argv[1]).href;
        const tries = [];
        const attempt = async (run) => {
            try { await run(); tries.push("open"); } catch (error) { tries.push(error.code); }
        };
        (async () => {
            const hooks = registerHooks({ resolve: () => ({ url: closed, shortCircuit: true }) });
            await attempt(() => require("one"));
            await attempt(() => import("two"));
            hooks.deregister();
            registerHooks({ load: (url, context, next) => next(closed, { ...context, format: "commonjs" }) });
            await attempt(() => require("./open/a.cjs"));
            await attempt(() => import("./open/a.cjs"));
            registerHooks({ load: (url, context, next) => url.startsWith("node:") ? next(url) : ({ source: "require('fs').readFileSync(process.argv[1])", format: "commonjs", shortCircuit: true }) });
            await attempt(() => require("./open/b.cjs"));
            console.log(tries.join());
        })();
    "#;
    let root = bmux_test_tmp::root().join(format!("hooks-{}", std::process::id()));
    std::fs::create_dir_all(root.join("open")).unwrap();
    let root = root.canonicalize().unwrap();
    for file in ["closed.cjs", "open/a.cjs", "open/b.cjs"] {
        std::fs::write(root.join(file), "exports.a = 1;").unwrap();
    }
    let open = format!("--allow-fs-read={}", root.join("open").display());
    let closed = root.join("closed.cjs");
    let args = [
        "--permission",
        &open,
        "--eval",
        code,
        closed.to_str().unwrap(),
    ];
    let (output, errors) = run(&root, &args);
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(
        output,
        format!("{}\n", ["ERR_ACCESS_DENIED"; 5].join(",")),
        "{errors}"
    );
}

#[test]
fn hooks_in_a_thread_are_as_in_node() {
    let (output, errors) = run(&programs(), &["thread.mjs"]);
    let expected = lines(include_str!("hooks/thread.out"));
    for (at, (line, expected)) in output.lines().zip(expected.lines()).enumerate() {
        assert_eq!(line, expected, "line {}, {errors}", at + 1);
    }
    assert_eq!(output.lines().count(), expected.lines().count(), "{errors}");
}

/// A program that waits for a hook would never end in Node.
#[test]
fn a_hook_in_a_thread_that_waits_for_nothing_is_an_error() {
    let code = r#"
        const { register, registerHooks } = require("module");
        const hook = `export async function resolve(name, context, next) {
            if (name === "never") await new Promise(() => {});
            if (name === "slow") await new Promise((done) => setTimeout(done, 300));
            if (name === "exit") process.exit(7);
            return { url: "data:text/javascript,export default '" + name + "'", shortCircuit: true };
        }`;
        register(`data:text/javascript,${encodeURIComponent(hook)}`);
        (async () => {
            await import("never").catch((error) => console.log(error.code));
            console.log((await import("slow")).default);
            const names = [];
            registerHooks({ resolve(name, context, next) { names.push(name); return next(name, context); } });
            console.log((await import("after")).default, names.join());
            import("exit").then(() => console.log("goes on"));
        })();
    "#;
    let output = program(&programs(), &["--eval", code]).output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        text, "ERR_LOADER_CHAIN_INCOMPLETE\nslow\nafter after\n",
        "{errors}"
    );
    assert_eq!(output.status.code(), Some(7), "{errors}");
}

/// Their thread does what it likes between the imports.
#[test]
fn a_program_does_not_wait_for_the_thread_of_hooks() {
    for work in [
        "setInterval(() => {}, 1)",
        "setTimeout(() => { for (;;) {} }, 0)",
    ] {
        let code = format!(
            "require('module').register('data:text/javascript,{}'); console.log('ends')",
            work.replace(' ', "%20")
        );
        let (output, errors) = run(&programs(), &["--eval", &code]);
        assert_eq!((&*output, &*errors), ("ends\n", ""));
    }
}

/// It needs the permission for threads, and has no others than the script.
#[test]
fn a_thread_of_hooks_is_restricted_as_the_script() {
    let hook = "import { readFileSync } from 'fs'; \
                export function initialize(path) { readFileSync(path); }";
    let code = format!(
        "try {{ require('module').register(`data:text/javascript,{hook}`, {{ data: process.argv[1] }}); }} \
         catch (error) {{ console.log(error.code, error.permission); }}"
    );
    let closed = programs().join("m.mjs");
    let closed = closed.to_str().unwrap();
    let (output, _) = run(&programs(), &["--permission", "--eval", &code, closed]);
    assert_eq!(output, "ERR_ACCESS_DENIED WorkerThreads\n");
    let args = ["--permission", "--allow-worker", "--eval", &code, closed];
    let (output, errors) = run(&programs(), &args);
    assert_eq!(output, "ERR_ACCESS_DENIED FileSystemRead\n", "{errors}");
}
