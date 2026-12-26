//! What only `bmux js` does with Node's modules: errors for what it lacks, and how a run ends
//! with the events of `process`. (`corpus` compares the rest with Node.)

use std::path::Path;

use support::{Run, run_code};

mod support;

fn run(code: &str) -> Run {
    run_code(code, Path::new("/"))
}

#[test]
fn what_is_missing_says_so() {
    let modules = run(r#"
        for (const load of [() => require("fs"), () => require("node:http")]) {
            try { load(); } catch (error) { console.log(error.code, error.message); }
        }
        import("vm").catch((error) => console.log(error.code, error.message));
    "#);
    assert_eq!(
        modules.out,
        "ERR_UNKNOWN_BUILTIN_MODULE Node's 'fs' module is not available in bmux js\n\
         ERR_UNKNOWN_BUILTIN_MODULE Node's 'http' module is not available in bmux js\n\
         ERR_UNKNOWN_BUILTIN_MODULE Node's 'vm' module is not available in bmux js\n"
    );
    let function = run(r#"
        try { require("util").diff("a", "b"); } catch (error) { console.log(error.code, error.message); }
    "#);
    assert_eq!(
        function.out,
        "ERR_METHOD_NOT_IMPLEMENTED Node's util.diff() is not available in bmux js\n"
    );
}

#[test]
fn exit_events_see_and_change_the_code() {
    let ended = run(r#"
        process.on("exit", (code) => { console.log("exit", code); process.exitCode = 7; });
        process.exit(3);
    "#);
    assert_eq!((ended.out.as_str(), ended.code), ("exit 3\n", 7));
    let failed = run(r#"
        process.on("exit", (code) => console.log("exit", code));
        throw new Error("no");
    "#);
    assert_eq!((failed.out.as_str(), failed.code), ("exit 1\n", 1));
    assert!(
        failed.err.starts_with("Uncaught Error: no\n"),
        "{}",
        failed.err
    );
    let nested = run(r#"
        process.on("exit", () => process.exit(9));
        process.exit(1);
    "#);
    assert_eq!((nested.err.as_str(), nested.code), ("", 9));
}

#[test]
fn a_handler_that_throws_ends_the_program() {
    let ended = run(r#"
        process.on("uncaughtException", () => { throw new Error("again"); });
        setTimeout(() => console.log("never"), 5);
        throw new Error("first");
    "#);
    assert_eq!((ended.out.as_str(), ended.code), ("", 1));
    assert!(ended.err.contains("again"), "{}", ended.err);
    let rejected = run(r#"
        process.on("uncaughtException", (error, origin) => console.log(error.code, origin));
        Promise.reject(1);
        setTimeout(() => console.log("goes on"), 5);
    "#);
    assert_eq!(
        (rejected.out.as_str(), rejected.code),
        ("ERR_UNHANDLED_REJECTION unhandledRejection\ngoes on\n", 0)
    );
}

#[test]
fn warnings_go_to_standard_error() {
    let warned = run(r#"process.emitWarning("careful", { code: "C1", detail: "Because." });"#);
    assert_eq!(warned.out, "");
    let (_, text) = warned.err.split_once(") ").unwrap();
    assert_eq!(text, "[C1] Warning: careful\nBecause.\n");
    assert!(warned.err.starts_with("(bmux js:"), "{}", warned.err);
}

#[test]
fn every_module_has_the_names_of_nodes() {
    let checked = run(r#"
        const { builtinModules } = require("module");
        const missing = [];
        (async () => {
            for (const name of builtinModules) {
                let values;
                try { values = await import(`node:${name}`); } catch { continue; }
                const own = require(name);
                for (const key of Object.keys(values)) {
                    if (key !== "default" && !(key in own)) missing.push(`${name}.${key}`);
                }
            }
            console.log(missing.filter((name) => !/^process\./.test(name)).join(" "));
        })();
    "#);
    assert_eq!(checked.err, "");
    // Values that are no functions, which are `undefined` here.
    let missing: Vec<_> = checked.out.split_whitespace().collect();
    let allowed = |name: &str| name.starts_with("constants.");
    assert!(missing.iter().all(|name| allowed(name)), "{missing:?}");
}
