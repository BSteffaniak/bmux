//! What of packages does not run here, which Node's answers (`corpus/packages`) cannot show.
#![allow(clippy::disallowed_methods)] // The files of tests.

mod support;

use std::path::{MAIN_SEPARATOR, PathBuf};

use bmux_js_host::{NativeSystem, System as _};
use support::{Run, relative, run};

/// Files in a directory that goes with this value.
struct Tree(PathBuf);

impl Tree {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let name = format!("bmux-js-host-{name}-{}", std::process::id());
        let root = bmux_test_tmp::root().join(name);
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        // As programs see it: the directory for tests may be a link, or have a short name.
        Self(NativeSystem::new().canonicalize(&root).unwrap())
    }

    /// Runs a file. Its paths are printed without the directory.
    fn run(&self, name: &str) -> Run {
        let mut run = run(&self.0.join(name), &[]);
        let root = format!("{}{MAIN_SEPARATOR}", self.0.display());
        run.err = relative(&run.err, &root);
        run
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn what_packages_cannot_have_is_named() {
    let tree = Tree::new(
        "refused",
        &[
            ("node_modules/types/package.json", r#"{"main": "index.ts"}"#),
            ("node_modules/types/index.ts", "export default 1;"),
            ("node_modules/native/index.node", ""),
            ("node_modules/broken/package.json", "{\n\"main\": }"),
        ],
    );
    let node_modules = |path: &str| format!("'node_modules/{path}' imported from main.mjs");
    for (name, message, code) in [
        (
            "types",
            format!(
                "Packages cannot have TypeScript files: {}",
                node_modules("types/index.ts")
            ),
            "ERR_UNSUPPORTED_NODE_MODULES_TYPE_STRIPPING",
        ),
        (
            "native",
            format!(
                "Files with this extension cannot be imported: {}",
                node_modules("native/index.node")
            ),
            "ERR_UNKNOWN_FILE_EXTENSION",
        ),
        (
            "gone",
            "Cannot find package 'gone' imported from main.mjs".to_string(),
            "ERR_MODULE_NOT_FOUND",
        ),
        (
            "broken",
            "Invalid package config node_modules/broken/package.json: a value is missing at line \
             2, column 9"
                .to_string(),
            "ERR_INVALID_PACKAGE_CONFIG",
        ),
    ] {
        std::fs::write(tree.0.join("main.mjs"), format!("import '{name}';")).unwrap();
        let run = tree.run("main.mjs");
        assert_eq!((run.code, run.out.as_str()), (1, ""), "{name}");
        assert!(
            run.err.starts_with(&format!("Uncaught [Error: {message}]")),
            "{name}: {}",
            run.err
        );
        assert!(run.err.contains(code), "{name}: {}", run.err);
    }
    let run = tree.run("node_modules/types/index.ts");
    assert!(
        run.err.ends_with("packages cannot have TypeScript files\n"),
        "{}",
        run.err
    );
}

#[test]
fn a_broken_package_json_of_the_program_is_reported() {
    let tree = Tree::new("own", &[("package.json", "{]"), ("a.js", "1")]);
    let run = tree.run("a.js");
    assert_eq!(run.code, 1);
    assert!(
        run.err
            .contains("Invalid package config package.json: a key in double quotes is missing"),
        "{}",
        run.err
    );
}

#[test]
#[cfg(unix)]
fn a_linked_package_of_a_workspace_may_be_typescript() {
    let tree = Tree::new(
        "workspace",
        &[
            ("packages/a/package.json", r#"{"exports": "./src/a.ts"}"#),
            (
                "packages/a/src/a.ts",
                "import { b } from './b'; export const a: string = b;",
            ),
            ("packages/a/src/b.ts", "export const b: string = 'typed';"),
            (
                "app/main.ts",
                "import { a } from '@w/a'; import old from 'old/part'; console.log(a, old);",
            ),
            ("app/node_modules/old/package.json", r#"{"type": "module"}"#),
            ("app/node_modules/old/part.ts", "not this"),
            ("app/node_modules/old/part.js", "export default 'compiled';"),
        ],
    );
    std::fs::create_dir(tree.0.join("app/node_modules/@w")).unwrap();
    std::os::unix::fs::symlink("../../../packages/a", tree.0.join("app/node_modules/@w/a"))
        .unwrap();
    let run = tree.run("app/main.ts");
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("typed compiled\n", "")
    );
}

#[test]
fn stack_traces_name_the_files_and_lines_of_modules() {
    let tree = Tree::new(
        "stacks",
        &[
            (
                "main.js",
                "#!/usr/bin/env node\nconst { fails } = require('fails');\nfunction outer() {\n  \
                 fails();\n}\nouter();",
            ),
            (
                "node_modules/fails/index.js",
                "'use strict';\n\nexports.fails = function fails() {\n  throw new Error('here');\n};",
            ),
            ("needs.js", "\n\nrequire('./throws.cjs');"),
            ("throws.cjs", "const a = 1;\n  null.x;"),
            ("main.mjs", "\nimport './throws.cjs';"),
            ("bad.js", "\nrequire('./broken');"),
            ("broken.js", "a;\nlet let = 1;"),
            ("bad.mjs", "\nimport './broken.js';"),
            (
                "caught.js",
                "try { require('./broken') } catch (e) { console.log(e.message) }",
            ),
            ("said/package.json", r#"{"type": "commonjs"}"#),
            ("said/index.js", "export default 1;"),
            ("said/bad.js", "require('./')"),
        ],
    );
    let error = |name: &str| {
        let run = tree.run(name);
        assert_eq!((run.code, run.out.as_str()), (1, ""), "{name}");
        run.err
    };
    assert_eq!(
        error("main.js"),
        "Uncaught Error: here\n    at fails (node_modules/fails/index.js:4:9)\n    at outer \
         (main.js:4:3)\n    at main.js:6:1\n"
    );
    let thrown = error("needs.js");
    assert!(thrown.starts_with("Uncaught TypeError: "), "{thrown}");
    assert!(
        thrown.ends_with("\n    at throws.cjs:2:3\n    at needs.js:3:1\n"),
        "{thrown}"
    );
    let thrown = error("main.mjs");
    assert!(thrown.contains("\n    at throws.cjs:2:3\n"), "{thrown}");
    let report = "broken.js:2:5\nlet let = 1;\n    ^\nUncaught SyntaxError: ";
    let thrown = error("bad.js");
    assert!(thrown.starts_with(report), "{thrown}");
    assert!(thrown.ends_with("\n    at bad.js:2:1\n"), "{thrown}");
    for name in ["broken.js", "bad.mjs"] {
        let thrown = error(name);
        assert!(thrown.starts_with(report), "{name}: {thrown}");
    }
    let caught = tree.run("caught.js").out;
    assert!(caught.contains("broken.js:2:5: "), "{caught}");
    for name in ["said/index.js", "said/bad.js"] {
        let thrown = error(name);
        assert!(
            thrown.starts_with("said/index.js:1:1\n"),
            "{name}: {thrown}"
        );
    }
}

#[test]
fn what_require_refuses_says_why() {
    let tree = Tree::new(
        "require",
        &[
            ("code.node", ""),
            ("main.jsx", ""),
            ("lib/waits.mjs", "await 1;"),
            ("lib/needs-waits.mjs", "import './waits.mjs';"),
            ("lib/imports-main.mjs", "import '../cycle.js';"),
            ("cycle.js", "require('./lib/imports-main.mjs');"),
            (
                "self.mjs",
                "import { createRequire } from './lib/get.cjs'; createRequire('./self.mjs');",
            ),
            (
                "lib/get.cjs",
                "exports.createRequire = () => require('../self.mjs');",
            ),
        ],
    );
    for (source, message) in [
        (
            "require('./code.node')",
            "Native code cannot be loaded: 'code.node'",
        ),
        (
            "require('./main.jsx')",
            "JSX is not supported: 'main.jsx' imported from main.jsx",
        ),
        (
            "require('dgram')",
            "Node's 'dgram' module is not available in bmux js",
        ),
        (
            "require('./lib/needs-waits.mjs')",
            "require() cannot be used on an ES module that waits (top-level await), or imports one \
             that does. Use import() instead.\n  From main.js\n  Requiring lib/needs-waits.mjs\n  \
             Waiting lib/waits.mjs",
        ),
        (
            "require('./cycle')",
            "Cannot import CommonJS Module cycle.js in a cycle. (from lib/imports-main.mjs)",
        ),
        (
            "import('./self.mjs').catch((e) => { throw e; })",
            "Cannot require() ES Module self.mjs in a cycle. (from lib/get.cjs)",
        ),
    ] {
        std::fs::write(tree.0.join("main.js"), source).unwrap();
        let run = tree.run("main.js");
        assert_eq!((run.code, run.out.as_str()), (1, ""), "{source}");
        assert!(
            run.err.contains(&format!("Error: {message}\n")),
            "{source}: {}",
            run.err
        );
    }
}

#[test]
fn chains_of_modules_end_in_an_error_not_a_crash() {
    let tree = Tree::new(
        "chain",
        &[(
            "main.js",
            "const M = module.constructor;
             let n = 0;
             M._extensions['.gen'] = (m) => { n++; m._compile(\"require('./x' + Math.random() + '.gen')\", m.id); };
             M._resolveFilename = (name) => name;
             try { require('a.gen'); } catch (e) { console.log(e.name, n > 100); }",
        )],
    );
    let run = tree.run("main.js");
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("RangeError true\n", "")
    );
}

#[test]
fn a_program_without_require_is_the_main_module_too() {
    let tree = Tree::new(
        "main",
        &[
            (
                "main.js",
                "this.a = 1; console.log(__filename, __dirname); import('./uses.cjs');",
            ),
            (
                "uses.cjs",
                "const main = process.mainModule;
                 console.log(main === require.main, main.id, main.exports, main.loaded);
                 console.log(require('./main') === main.exports, main.filename);",
            ),
        ],
    );
    let run = tree.run("main.js");
    let out = relative(&run.out, &tree.0.to_string_lossy());
    assert_eq!(
        (out.as_str(), run.err.as_str()),
        ("/main.js \ntrue . { a: 1 } true\ntrue /main.js\n", "")
    );
}

#[test]
fn code_in_no_file_has_require_too() {
    let tree = Tree::new(
        "eval",
        &[
            ("part.js", "exports.part = module.parent.id;"),
            ("typed.js", "1;"),
        ],
    );
    let run = support::run_code(
        "console.log(require('./part.js').part, typeof module, __filename, this === globalThis, \
         Object.keys(globalThis).includes('require'))",
        &tree.0,
    );
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("[eval] object [eval] true false\n", "")
    );
    let run = support::run_code(
        "const module = 1; var require = 2; console.log(module, require)",
        &tree.0,
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("1 2\n", ""));
    let run = support::run_code(
        "import './typed.js'; console.log(typeof require, typeof exports)",
        &tree.0,
    );
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("undefined undefined\n", "")
    );
}

#[test]
fn files_of_no_said_type_are_what_their_syntax_says() {
    let tree = Tree::new(
        "unsaid",
        &[
            (
                "main.js",
                "import { x } from './module.js'; import y from './script.js';
                 console.log(x, y, await 3, typeof require);",
            ),
            ("module.js", "export const x = typeof module;"),
            ("script.js", "module.exports = typeof module;"),
        ],
    );
    let run = tree.run("main.js");
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("undefined object 3 undefined\n", "")
    );
}

#[test]
fn running_a_file_does_not_complete_process() {
    let tree = Tree::new(
        "process",
        &[(
            "main.js",
            "const late = () => Object.getOwnPropertyNames(process).includes('version');\n\
             console.log(module === process.mainModule, late(), process.version !== undefined, late());",
        )],
    );
    let run = tree.run("main.js");
    // Completing it takes longer than starting a short script.
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("true false true true\n", "")
    );
}
