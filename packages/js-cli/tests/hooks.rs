//! `registerHooks` of Node's `module`. The programs are in `hooks`, with what Node 24 prints for
//! them.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The processes of tests.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn programs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/hooks")
}

/// Standard output and error of a run in `directory`.
fn run(directory: &Path, args: &[&str]) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .args(args)
        .current_dir(directory)
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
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
