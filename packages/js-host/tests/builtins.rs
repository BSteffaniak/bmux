//! What only `bmux js` does with Node's modules: errors for what it lacks, and how a run ends
//! with the events of `process`. (`corpus` compares the rest with Node.)

use std::path::Path;

use support::{Run, run_code};

mod support;

fn run(code: &str) -> Run {
    run_code(code, Path::new("/"))
}

#[test]
fn only_what_is_watched_with_persistence_keeps_the_program() {
    let run = run(r#"
        const fs = require("fs"), root = fs.mkdtempSync(require("path").join(require("os").tmpdir(), "js-watch-"));
        const none = () => {};
        fs.watchFile("none", { interval: 20, persistent: false }, none);
        fs.watch(root, { persistent: false }, none);
        fs.watch(root).unref();
        const watcher = fs.watch(root);
        let ended = false;
        setTimeout(() => { ended = true; fs.rmdirSync(root); watcher.close(); }, 50).unref();
        process.on("exit", () => console.log(ended));
    "#);
    assert_eq!(
        (run.out.as_str(), run.err.as_str(), run.code),
        ("true\n", "", 0)
    );
}

/// An import of only some names spares the others: nobody may notice.
#[test]
fn imports_of_some_names_have_the_same_values() {
    let run = run(r#"
        import fs, { readFileSync } from "fs";
        import { ReadStream, promises } from "node:fs";
        import * as all from "fs";
        export { createReadStream as made } from "fs";
        const later = await import("fs");
        const own = await import("node:fs/promises");
        console.log(fs === all.default, readFileSync === all.readFileSync, ReadStream === all.ReadStream, later === all,
            promises === all.promises, own.default === promises, Object.keys(fs).every((name) => fs[name] === all[name]));
    "#);
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("true true true true true true true\n", "")
    );
    let none = self::run(r#"import { nope } from "fs"; import "path";"#).err;
    assert!(
        none.contains("The requested module 'fs' does not provide an export named 'nope'"),
        "{none}"
    );
}

#[test]
fn what_is_missing_says_so() {
    let modules = run(r#"
        for (const name of [...require("module").builtinModules, "node:none"]) {
            try { require(name); } catch (error) { console.log(name, error.code, error.message); }
        }
    "#);
    assert_eq!(
        modules.out,
        "node:none ERR_UNKNOWN_BUILTIN_MODULE No such built-in module: node:none\n"
    );
    let function = run(r#"
        try { require("util").diff("a", "b"); } catch (error) { console.log(error.code, error.message); }
    "#);
    assert_eq!(
        function.out,
        "ERR_METHOD_NOT_IMPLEMENTED Node's util.diff() is not available in bmux js\n"
    );
}

/// What the modules that cannot act yet refuse, and that programs can extend all of their classes.
#[test]
fn what_cannot_act_yet_says_so() {
    let refused = run(r#"
        const http = require("http"), net = require("net");
        const { createHook } = require("async_hooks");
        const attempt = (act) => {
            try { act(); console.log("nothing"); } catch (error) {
                console.log(error.code, error.message.replace(/^Node's (.*)\(\)( .*)? is not available in bmux js$/, "$1$2"));
            }
        };
        attempt(() => new net.Socket({ fd: 1 }));
        attempt(() => new (require("tls").TLSSocket)().renegotiate());
        attempt(() => require("tls").createServer().getTicketKeys());
        attempt(() => createHook({}).enable());
        const socket = new net.Socket();
        socket.on("error", (error) => console.log("error", error.message));
        socket.write("x");
    "#);
    let expected = [
        "net.Socket with fd or onread",
        "tls.TLSSocket.renegotiate",
        "tls.Server.getTicketKeys",
        "async_hooks.AsyncHook.enable",
    ];
    let lines: Vec<_> = refused.out.lines().collect();
    let expected: Vec<_> = expected
        .iter()
        .map(|name| format!("ERR_METHOD_NOT_IMPLEMENTED {name}"))
        .collect();
    assert_eq!(lines[..expected.len()], expected, "{}", refused.err);
    assert_eq!(lines[expected.len()..], ["error Socket is closed"]);

    let extended = run(r#"
        const { builtinModules } = require("module");
        let classes = 0;
        for (const name of builtinModules) {
            if (/^(crypto|buffer|module|assert|constants|zlib|process)/.test(name)) continue;
            let all;
            try { all = require(name); } catch (error) {
                if (error.code !== "ERR_UNKNOWN_BUILTIN_MODULE") throw error;
                continue;
            }
            for (const key of Object.keys(all)) {
                if (!/^[A-Z]/.test(key) || typeof all[key] !== "function") continue;
                const Own = class extends all[key] { own() { return true; } };
                if (Own.prototype.own() && Object.getPrototypeOf(Own.prototype) === all[key].prototype) classes++;
                else console.log(name, key);
            }
        }
        console.log(classes > 70);
    "#);
    assert_eq!(
        (extended.out.as_str(), extended.err.as_str()),
        ("true\n", "")
    );
}

/// `graceful-fs` asks it so.
#[test]
fn constants_have_the_methods_of_objects() {
    let run = run("console.log(require('constants').hasOwnProperty('O_RDONLY'))");
    assert_eq!((run.out.as_str(), run.err.as_str()), ("true\n", ""));
}

/// A `FileHandle` that nothing holds is closed, with Node's warnings.
#[test]
fn lost_file_handles_are_closed() {
    let run = run(r#"
        const { open } = require("fs/promises"), fs = require("fs");
        const directory = fs.mkdtempSync(require("path").join(require("os").tmpdir(), "bmux-js-lost-"));
        const file = require("path").join(directory, "file");
        fs.writeFileSync(file, "");
        const warnings = [];
        process.on("warning", (w) => warnings.push(`${w.name} ${w.code} ${w.message.replace(/\d+/, "N").slice(0, 45)}`));
        let numbers = [];
        async function lose() {
            for (let i = 0; i < 3; i++) numbers.push((await open(file)).fd);
        }
        async function main() {
            await lose();
            const kept = await open(file);
            for (let i = 0; i < 400 && warnings.length < 4; i++) {
                for (let j = 0; j < 100; j++) new Array(10000).fill(j);
                await new Promise((resolve) => setImmediate(resolve));
            }
            console.log(warnings.sort().join("\n"));
            const isOpen = (fd) => { try { fs.fstatSync(fd); return true; } catch { return false; } };
            console.log(numbers.map(isOpen).join(), isOpen(kept.fd));
            await kept.close();
            fs.rmSync(directory, { recursive: true });
        }
        main();
    "#);
    assert_eq!(
        run.out,
        "DeprecationWarning DEP0137 Closing a FileHandle object on garbage collec\n\
         Warning undefined Closing file descriptor N on garbage collecti\n\
         Warning undefined Closing file descriptor N on garbage collecti\n\
         Warning undefined Closing file descriptor N on garbage collecti\n\
         false,false,false true\n",
        "{}",
        run.err
    );
}

/// Reading where a file stands and at positions, by several threads at a time.
#[test]
fn positions_do_not_disturb_each_other() {
    let run = run(r#"
        const { open, mkdtemp, rm, writeFile } = require("fs/promises"), path = require("path");
        async function main() {
            const directory = await mkdtemp(path.join(require("os").tmpdir(), "bmux-js-places-"));
            const name = path.join(directory, "file");
            await writeFile(name, Uint8Array.from({ length: 4096 }, (_, i) => i / 16));
            const seen = new Array(256).fill(0);
            const file = await open(name);
            const all = [];
            for (let i = 0; i < 256; i++) {
                all.push(file.read(Buffer.alloc(1), 0, 1, i * 16).then(({ buffer }) => buffer[0] === i));
                all.push(file.read(Buffer.alloc(16), 0, 16).then(({ buffer }) => { seen[buffer[0]]++; return true; }));
            }
            console.log((await Promise.all(all)).every(Boolean), seen.every((n) => n === 1));
            await file.close();
            await rm(directory, { recursive: true });
        }
        main();
    "#);
    assert_eq!((run.out.as_str(), run.err.as_str()), ("true true\n", ""));
}

/// What works alike on every system.
#[test]
fn files_are_written_and_read() {
    let run = run(r#"
        const fs = require("fs"), path = require("path");
        const root = fs.mkdtempSync(path.join(require("os").tmpdir(), "bmux-js-files-"));
        const at = (...names) => path.join(root, ...names);
        fs.mkdirSync(at("a", "b"), { recursive: true });
        fs.writeFileSync(at("a", "one"), "ONE");
        fs.appendFileSync(at("a", "one"), " more");
        fs.copyFileSync(at("a", "one"), at("a", "b", "two"));
        fs.renameSync(at("a", "one"), at("a", "three"));
        console.log(fs.readFileSync(at("a", "b", "two"), "utf8"), fs.readdirSync(at("a")));
        const { size } = fs.statSync(at("a", "three"));
        console.log(size, fs.statSync(at("a")).isDirectory(), fs.existsSync(at("a", "one")));
        const fd = fs.openSync(at("a", "three"), "r+");
        const four = Buffer.alloc(4);
        console.log(fs.readSync(fd, four, 0, 4, 4), String(four), fs.writeSync(fd, "one"), fs.readFileSync(fd, "utf8"));
        fs.closeSync(fd);
        for (const act of [() => fs.readFileSync(at("none")), () => fs.closeSync(fd), () => fs.mkdirSync(at("a")), () => fs.rmdirSync(at("a"))])
            try { act(); } catch (error) { console.log(error.code, error.syscall); }
        fs.rmSync(root, { recursive: true });
        console.log(fs.existsSync(root));
        try { fs.openAsBlob("x"); } catch (error) { console.log(error.message); }
    "#);
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        (
            "ONE more [ 'b', 'three' ]\n8 true false\n4 more 3  more\n\
             ENOENT open\nEBADF close\nEEXIST mkdir\nENOTEMPTY rmdir\nfalse\n\
             Node's fs.openAsBlob() is not available in bmux js\n",
            ""
        )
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
                try { values = await import(`node:${name.replace("node:", "")}`); } catch { continue; }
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
    let allowed = |name: &str| {
        let is_zstd = name.starts_with("zlib.") && name.contains("std");
        is_zstd
            || name.starts_with("constants.")
            || name.starts_with("_http_")
            || name == "async_hooks.asyncWrapProviders"
    };
    assert!(missing.iter().all(|name| allowed(name)), "{missing:?}");
}

/// What the modules that are here so that programs load do not do.
#[test]
fn what_would_act_says_what_is_missing() {
    let run = run(r#"
        const { Session, open } = require("inspector");
        const repl = require("repl");
        const { HTTPParser, freeParser } = require("_http_common"), { WASI } = require("wasi");
        for (const act of [
            () => open(), () => new Session().connect(), () => repl.start(), () => new repl.REPLServer(),
            () => require("trace_events").createTracing({ categories: ["node"] }).enable(),
            () => new WASI({ version: "preview1" }), () => new HTTPParser(), () => freeParser(),
            () => new (require("_stream_wrap"))(), () => { process.report.reportOnFatalError = true; },
        ]) {
            try { act(); console.log("acted", String(act)); } catch ({ code, message }) {
                console.log(code === "ERR_METHOD_NOT_IMPLEMENTED" ? "" : code, message.replace(" is not available in bmux js", ""));
            }
        }
        console.log(process.report.reportOnFatalError);
    "#);
    assert_eq!(run.err, "");
    let refused = [
        "inspector.open()",
        "inspector.Session.connect()",
        "repl.start()",
        "repl.REPLServer()",
        "trace_events.Tracing.enable()",
        "wasi.WASI()",
        "_http_common.HTTPParser()",
        "_http_common.freeParser()",
        "tls.JSStreamSocket()",
        "process.report.reportOnFatalError()",
    ];
    let mut expected: Vec<_> = refused.map(|name| format!(" Node's {name}")).into();
    expected.push("false".to_string());
    assert_eq!(run.out.lines().collect::<Vec<_>>(), expected);
}

/// Programs that find no `node:sqlite` take a package.
#[test]
fn sqlite_is_not_there() {
    let run = run(r#"
        const { builtinModules, isBuiltin } = require("module");
        try { require("node:sqlite"); } catch ({ code }) { console.log(code); }
        import("node:sqlite").catch(({ code }) => console.log(code));
        import("data:text/javascript,import 'node:sqlite'").catch(({ code }) => console.log(code));
        console.log(process.getBuiltinModule("node:sqlite"), isBuiltin("node:sqlite"), builtinModules.some((name) => name.includes("sqlite")));
    "#);
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        (
            "ERR_UNKNOWN_BUILTIN_MODULE\nundefined false false\nERR_UNKNOWN_BUILTIN_MODULE\nERR_UNKNOWN_BUILTIN_MODULE\n",
            ""
        )
    );
}

#[test]
fn reports_are_written_to_files() {
    let run = run(r#"
        const { report } = process, fs = require("fs"), path = require("path");
        report.directory = fs.mkdtempSync(path.join(require("os").tmpdir(), "js-report-"));
        const read = (name) => fs.readFileSync(path.join(report.directory, name), "utf8").trim();
        report.compact = true;
        console.log(report.writeReport("a.json"), read("a.json").split("\n").length, JSON.parse(read("a.json")).header.filename);
        report.compact = false;
        const name = report.writeReport(new Error("given")), { header, javascriptStack } = JSON.parse(read(name));
        console.log(name.replace(/\d{8}\.\d{6}\.\d+/, "when"), header.trigger, header.filename === name, javascriptStack.message);
        report.filename = "named.json";
        console.log(report.writeReport(), fs.readdirSync(report.directory).length);
        fs.rmSync(report.directory, { recursive: true });
    "#);
    assert_eq!(
        run.out,
        "a.json 1 a.json\nreport.when.0.001.json API true Error: given\nnamed.json 3\n"
    );
    let told = "Node.js report completed\n";
    assert_eq!(run.err.matches(told).count(), 3, "{}", run.err);
    assert!(
        run.err
            .starts_with("\nWriting Node.js report to file: a.json\n")
    );
}

#[test]
fn buffers_stay_within_their_bounds() {
    let sizes = run(r#"
        const attempt = (f) => { try { console.log(f()); } catch (error) { console.log(error.code, error.message); } };
        attempt(() => Buffer.alloc(-1));
        attempt(() => Buffer.alloc(2 ** 31 + 1));
        attempt(() => Buffer.alloc(2 ** 28).toString("hex"));
        attempt(() => Buffer.alloc(8).toString("utf8", 2 ** 40, 2 ** 41).length);
        attempt(() => Buffer.from("ab").buffer.byteLength);
        const { buffer } = Buffer.from("abcd");
        const view = Buffer.from(buffer);
        structuredClone(buffer, { transfer: [buffer] });
        attempt(() => [view.length, view.toString(), view.write("a"), view.indexOf("a"), view]);
        attempt(() => view.readUInt8(0));
    "#);
    assert_eq!(
        sizes.out,
        "ERR_OUT_OF_RANGE The value of \"size\" is out of range. It must be >= 0 && <= 2147483648. Received -1\n\
         ERR_OUT_OF_RANGE The value of \"size\" is out of range. It must be >= 0 && <= 2147483648. Received 2147483649\n\
         ERR_STRING_TOO_LONG Cannot create a string longer than 0x1fffffe8 characters\n\
         0\n\
         2\n\
         [ 0, '', 0, -1, <Buffer > ]\n\
         ERR_BUFFER_OUT_OF_BOUNDS Attempt to access memory outside buffer bounds\n",
        "{}",
        sizes.err
    );
}

#[test]
fn the_global_buffer_is_made_when_it_is_used() {
    let used = run(r#"
        const { get, set, configurable, enumerable } = Object.getOwnPropertyDescriptor(globalThis, "Buffer");
        console.log(typeof get, typeof set, configurable, enumerable);
        console.log(Buffer === require("buffer").Buffer, Object.getOwnPropertyDescriptor(globalThis, "Buffer").writable);
        Buffer = 1;
        console.log(Buffer, typeof require("buffer").Buffer);
    "#);
    assert_eq!(
        used.out,
        "function function true false\ntrue true\n1 function\n"
    );
    assert_eq!(run("Buffer = 1; console.log(Buffer);").out, "1\n");
}

#[test]
fn a_failed_assertion_reads_little_of_a_long_line() {
    // One line, as a bundle has them: an unanchored search over it would take minutes.
    let long = "a".repeat(1 << 20);
    let code = format!(
        "const assert = require('assert'); const start = performance.now(); let text; \
         /* {long} */ try {{ assert.ok(0) }} catch (error) {{ text = error.message }} \
         /* {long} */ console.log(text, performance.now() - start < 2000); \
         try {{ assert('{long}' === 1) }} catch (error) {{ console.log(error.message.length) }}"
    );
    let ended = run(&code);
    assert_eq!(
        ended.out, "The expression evaluated to a falsy value:\n\n  assert.ok(0)\n true\n10047\n",
        "{}",
        ended.err
    );
}

#[test]
fn a_url_can_hold_a_module() {
    let found = run(r##"
        const show = async (url) => {
            try {
                const { default: value, ...more } = await import(url);
                console.log(value, Object.keys(more).join());
            } catch (error) { console.log(error.name, error.code, error.message); }
        };
        (async () => {
            const javascript = "data:text/javascript,";
            await show(`${javascript}export default import.meta.url`);
            await show(`data:text/javascript;base64,${btoa("export const a = 1; export default 5")}`);
            await show('data:text/javascript;charset=utf-8,export default "%C3%A9 \u00e9"');
            await show("data:TEXT/JAVASCRIPT,\nexport default 7#more");
            await show('data:application/json,{"a":1}');
            await show("data:text/plain,abc");
            await show(`${javascript}import fs from "fs"; export default typeof fs.readFileSync`);
            await show(`${javascript}import "./a.js"`);
            await show(`${javascript}import "name"`);
            await show(`${javascript}export default await import("${javascript}export default 9").then((m) => m.default)`);
        })();
    "##);
    assert_eq!(found.err, "");
    let unresolved = |name: &str| {
        format!(
            "TypeError ERR_UNSUPPORTED_RESOLVE_REQUEST Failed to resolve module specifier \"{name}\" \
             from \"data:text/javascript,import \"{name}\"\": Invalid relative URL or base scheme is \
             not hierarchical."
        )
    };
    assert_eq!(
        found.out.lines().collect::<Vec<_>>(),
        [
            "data:text/javascript,export default import.meta.url ",
            "5 a",
            "\u{e9} \u{e9} ",
            "7 ",
            "{ a: 1 } ",
            "RangeError ERR_UNKNOWN_MODULE_FORMAT Unknown module format: text/plain for URL \
             data:text/plain,abc",
            "function ",
            &unresolved("./a.js"),
            &unresolved("name"),
            "9 ",
        ]
    );
}

/// A report is written when its signal comes, which a listener of the program hears too, and when
/// nothing took an error.
#[test]
#[cfg(unix)]
fn reports_are_written_by_themselves() {
    let run = run(r#"
        const fs = require("fs"), path = require("path"), { report } = process, { kill, pid } = process;
        const files = [];
        fs.writeFileSync = (file, text) => { const { header, javascriptStack } = JSON.parse(text); files.push([path.basename(file), header.event, header.trigger, javascriptStack.message]); };
        report.filename = "own.json";
        report.reportOnSignal = true;
        console.log(process.listenerCount("SIGUSR2"));
        report.signal = "SIGUSR1";
        console.log(process.listenerCount("SIGUSR2"), process.listenerCount("SIGUSR1"));
        process.once("SIGUSR1", () => setImmediate(() => {
            console.log(files);
            report.reportOnSignal = false;
            console.log(process.listenerCount("SIGUSR1"), report.signal);
            report.reportOnUncaughtException = true;
            process.once("uncaughtException", () => {
                console.log(files.length);
                setTimeout(() => { throw new TypeError("mine"); });
            });
            process.on("exit", () => console.log(files[1]));
            throw 1;
        }));
        process.kill(pid, "SIGUSR1");
        setTimeout(() => {}, 1e9).unref();
        const waits = setInterval(() => { if (files.length > 0) clearInterval(waits); }, 1);
    "#);
    let out = "1\n0 1\n[ [ 'own.json', 'SIGUSR1', 'Signal', '' ] ]\n0 SIGUSR1\n1\n[ 'own.json', 'Exception', 'Exception', 'TypeError: mine' ]\n";
    assert_eq!(run.out, out);
    assert!(
        run.err.contains("Writing Node.js report to file: own.json"),
        "{}",
        run.err
    );
}
